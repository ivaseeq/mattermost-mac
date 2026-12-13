// Run with scripts/test-live, or with its environment from a disposable stock
// fixture. Set MM_TEST_FILE_SEARCH_DISABLED=1 only on a fixture provisioned
// with ServiceSettings.EnableFileSearch=false before the test starts.
use futures_util::FutureExt;
use mm_client::{ChannelVisibility, Client, Error, FileSearchHit, FileSearchTarget};
use reqwest::{StatusCode, redirect};
use std::{collections::HashSet, env, panic::AssertUnwindSafe, time::Duration};
use url::{Host, Url};
use uuid::Uuid;

// A synthetic transparent 1×1 GIF. Only the separate preview checks read it back.
const GIF: &[u8] = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff\x21\xf9\x04\x01\x00\x00\x00\x00\x2c\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02\x44\x01\x00\x3b";

fn fixture(name: &str) -> String {
    env::var(name).unwrap_or_else(|_| panic!("Missing fixture variable {name}"))
}

fn loopback_fixture() -> Url {
    let base = Url::parse(&fixture("MM_TEST_URL")).expect("Invalid fixture URL");
    let loopback = match base.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    assert!(
        loopback
            && base.scheme() == "http"
            && base.port().is_some_and(|port| port != 0)
            && base.path() == "/"
            && base.username().is_empty()
            && base.password().is_none()
            && base.query().is_none()
            && base.fragment().is_none(),
        "Use the numeric loopback HTTP URL from the disposable fixture"
    );
    base
}

fn assert_matches_files(
    hits: &[FileSearchHit],
    filename: &str,
    expected: &[(&FileSearchTarget, bool)],
) {
    assert!(
        hits.len() == expected.len()
            && expected.iter().all(|(target, reply)| {
                hits.iter().any(|hit| {
                    hit.target == **target && hit.name == filename && hit.thread_reply == *reply
                })
            }),
        "Expected exactly the fixture attachments with their original file, post and channel IDs"
    );
}

fn denied<T>(result: Result<T, Error>, operation: &str) {
    assert!(
        matches!(
            result,
            Err(Error::Http(StatusCode::FORBIDDEN | StatusCode::NOT_FOUND))
        ),
        "{operation} must reject a nonmember before exposing private data"
    );
}

#[tokio::test]
#[ignore = "requires a disposable loopback stock Mattermost fixture with two synthetic accounts"]
async fn stock_file_discovery_keeps_exact_attachments_and_respects_revocation() {
    let base = loopback_fixture();
    let team = fixture("MM_TEST_TEAM");
    let token_a = fixture("MM_TEST_TOKEN_A");
    let token_b = fixture("MM_TEST_TOKEN_B");
    let expect_disabled = match env::var("MM_TEST_FILE_SEARCH_DISABLED").as_deref() {
        Err(env::VarError::NotPresent) | Ok("0") => false,
        Ok("1") => true,
        _ => panic!("MM_TEST_FILE_SEARCH_DISABLED must be 0 or 1"),
    };
    let author = Client::resume(base.as_str(), &token_a)
        .await
        .expect("Resume the synthetic channel owner");
    let reader = Client::resume(base.as_str(), &token_b)
        .await
        .expect("Resume the synthetic reader");
    assert!(
        author.me().id == fixture("MM_TEST_USER_ID_A")
            && reader.me().id == fixture("MM_TEST_USER_ID_B")
            && author.me().username == fixture("MM_TEST_USER_A")
            && reader.me().username == fixture("MM_TEST_USER_B")
            && author.me().id != reader.me().id,
        "Both sessions must match the distinct synthetic fixture accounts"
    );
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .expect("Build a local fixture transport");

    let nonce = Uuid::new_v4().simple().to_string();
    let channel = author
        .create_channel(
            &team,
            "Synthetic file discovery",
            &format!("postroom-files-{nonce}"),
            ChannelVisibility::Private,
        )
        .await
        .expect("Create a private channel for this test");
    let room = channel.id.as_str();
    let term = format!("postroomfile{nonce}");
    let filename = format!("{term}.gif");
    let no_retained_rooms = HashSet::new();

    let outcome = AssertUnwindSafe(async {
        denied(
            reader.channel_files_page(&team, room, None).await,
            "Channel files before joining",
        );
        author
            .add_channel_member(room, &reader.me().id)
            .await
            .expect("Join the synthetic reader to the test room");

        let first = author
            .upload_pasted_image(room, &filename, GIF.to_vec())
            .await
            .expect("Upload the synthetic root attachment");
        let root = author
            .send_with_files(
                room,
                None,
                "Synthetic attachment on a thread root",
                &format!("file-discovery-root-{nonce}"),
                std::slice::from_ref(&first.id),
            )
            .await
            .expect("Attach the first file to the root");

        // A later upload by the reader also exercises revocation for an uploader.
        tokio::time::sleep(Duration::from_millis(5)).await;
        let second = reader
            .upload_pasted_image(room, &filename, GIF.to_vec())
            .await
            .expect("Upload the identically named reply attachment");
        let reply = reader
            .send_with_files(
                room,
                Some(&root.id),
                "Synthetic attachment on a thread reply",
                &format!("file-discovery-reply-{nonce}"),
                std::slice::from_ref(&second.id),
            )
            .await
            .expect("Attach the second file to the reply");
        assert!(
            first.id != second.id && root.id != reply.id && reply.root_id == root.id,
            "The same filename must have distinct attachments and source posts"
        );

        let root_target = FileSearchTarget {
            file_id: first.id,
            post_id: root.id,
            channel_id: room.into(),
        };
        let reply_target = FileSearchTarget {
            file_id: second.id,
            post_id: reply.id,
            channel_id: room.into(),
        };
        let targets = [root_target, reply_target];
        let expected = [(&targets[0], false), (&targets[1], true)];
        let wrong_post = FileSearchTarget {
            file_id: targets[1].file_id.clone(),
            ..targets[0].clone()
        };

        let files = reader
            .channel_files_page(&team, room, None)
            .await
            .expect("List verified channel attachments");
        assert_matches_files(&files.files, &filename, &expected);
        assert!(
            files.older.is_none(),
            "The fixture channel has one history window"
        );
        for target in &targets {
            assert!(
                reader
                    .confirm_channel_file(&team, target)
                    .await
                    .expect("Confirm an exact channel attachment")
            );
        }
        assert!(
            !reader
                .confirm_channel_file(&team, &wrong_post)
                .await
                .expect("Reject a file assigned to the identically named neighbor")
        );

        let first_page = reader
            .search_file_names(&team, &term, 0, &no_retained_rooms)
            .await;
        if expect_disabled {
            assert!(
                matches!(first_page, Err(Error::Http(StatusCode::NOT_IMPLEMENTED))),
                "An explicitly disabled fixture must report 501"
            );
            let response = http
                .post(
                    base.join(&format!("api/v4/teams/{team}/files/search"))
                        .expect("File search route"),
                )
                .bearer_auth(&token_b)
                .json(&serde_json::json!({"terms":term,"page":0,"per_page":40}))
                .send()
                .await
                .unwrap_or_else(|_| panic!("Check the stock disabled-file-search response"));
            assert!(response.status() == StatusCode::NOT_IMPLEMENTED);
            let reason: serde_json::Value = response
                .json()
                .await
                .unwrap_or_else(|_| panic!("Read the stock application error"));
            assert!(
                reason["id"].as_str() == Some("store.sql_file_info.search.disabled"),
                "501 must come from Mattermost's disabled file search setting"
            );
        } else {
            let first_page = first_page.expect("Stock SQL file search must succeed on page zero");
            assert_matches_files(&first_page.hits, &filename, &expected);
            assert!(
                first_page.order.len() == targets.len()
                    && targets
                        .iter()
                        .all(|target| first_page.order.contains(&target.file_id))
                    && first_page.allowed_rooms.contains(room)
                    && first_page.can_probe_next,
                "The index order must include both confirmed file IDs and allow a next-page probe"
            );
            let older = reader
                .search_file_names(&team, &term, 1, &no_retained_rooms)
                .await
                .expect("Probe the next SQL file search page");
            assert!(
                older.order.is_empty() && older.hits.is_empty() && !older.can_probe_next,
                "Stock SQL file search only serves page zero"
            );
        }

        assert_matches_files(
            &reader
                .refresh_file_names(&team, &term, &targets)
                .await
                .expect("Refresh exact file search results"),
            &filename,
            &expected,
        );
        assert!(
            reader
                .refresh_file_names(&team, &term, std::slice::from_ref(&wrong_post))
                .await
                .expect("Check a file with a mismatched source")
                .is_empty()
        );

        // Original preview is an explicit operation, separate from discovery.
        let exact_reply = &targets[1];
        assert!(
            reader
                .post_gif_original(room, &exact_reply.post_id, &exact_reply.file_id)
                .await
                .expect("Read the exact GIF for an authorized preview")
                .as_slice()
                == GIF
        );
        denied(
            reader
                .post_gif_original(room, &wrong_post.post_id, &wrong_post.file_id)
                .await,
            "Preview with a mismatched source post",
        );

        author
            .remove_channel_member(room, &reader.me().id)
            .await
            .expect("Revoke the synthetic reader's channel membership");
        denied(
            reader.channel_files_page(&team, room, None).await,
            "Channel files after revocation",
        );
        denied(
            reader.confirm_channel_file(&team, exact_reply).await,
            "Previously confirmed attachment after revocation",
        );
        assert!(
            reader
                .refresh_file_names(&team, &term, &targets)
                .await
                .expect("Reauthorize known search results after revocation")
                .is_empty()
        );
        if !expect_disabled {
            let retained_rooms = HashSet::from([room.to_owned()]);
            let fresh = reader
                .search_file_names(&team, &term, 0, &retained_rooms)
                .await
                .expect("Search again as the revoked reader");
            assert!(
                fresh.hits.is_empty()
                    && !fresh.allowed_rooms.contains(room)
                    && targets
                        .iter()
                        .all(|target| !fresh.order.contains(&target.file_id)),
                "The revoked room and both known file IDs must leave the search results"
            );
        }
        denied(
            reader
                .post_gif_original(room, &exact_reply.post_id, &exact_reply.file_id)
                .await,
            "Uploader preview after membership revocation",
        );
        assert_matches_files(
            &author
                .channel_files_page(&team, room, None)
                .await
                .expect("The remaining member still has access")
                .files,
            &filename,
            &expected,
        );
    })
    .catch_unwind()
    .await;

    // Archive only the test's private channel, even on assertion failure.
    let mut archive = base
        .join("api/v4/channels/")
        .expect("Channel cleanup route");
    archive
        .path_segments_mut()
        .expect("Channel cleanup path")
        .pop_if_empty()
        .push(room);
    let archived = http.delete(archive).bearer_auth(token_a).send().await;
    if let Err(failure) = outcome {
        std::panic::resume_unwind(failure);
    }
    assert!(
        archived.is_ok_and(|response| response.status().is_success()),
        "The test's private channel must be archived during cleanup"
    );
}
