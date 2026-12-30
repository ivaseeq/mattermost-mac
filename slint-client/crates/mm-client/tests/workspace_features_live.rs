// Run only against the disposable loopback fixture used by scripts/test-live.
use mm_client::{
    ChannelEdit, ChannelPostingAccess, ChannelText, ChannelVisibility, Client, ForwardError,
    ForwardPost, PostingAccess,
};
use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::json;
use std::{env, time::Duration};
use url::Url;
use uuid::Uuid;

const INITIAL_HEADER: &str = "Planned workspace checks";
const DESCRIPTION: &str = "Synthetic description that must survive a header-only edit.";
const COMMENT: &str = "Please review this fixture link.";

fn fixture_var(name: &str) -> String {
    env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| panic!("Configure fixture variable {name}"))
}

async fn fixture_account(
    base: &Url,
    token: &str,
    expected_id: &str,
    expected_name: &str,
) -> Client {
    let client = Client::resume_saved(base.as_str(), token, expected_id, false)
        .await
        .expect("authenticate disposable fixture account");
    assert!(
        client.me().username == expected_name,
        "unexpected fixture account name"
    );
    client
}

fn expect_forward<T>(result: Result<T, ForwardError>, stage: &str) -> T {
    match result {
        Ok(value) => value,
        Err(ForwardError::Changed) => panic!("{stage}: source or destination did not match"),
        Err(ForwardError::Access(error)) => panic!("{stage}: {error:?}"),
        Err(ForwardError::Membership { error, .. }) => {
            panic!("{stage}: membership check failed with {error:?}")
        }
    }
}

#[derive(Deserialize)]
struct CreatedChannel {
    id: String,
    team_id: String,
    name: String,
    #[serde(rename = "type")]
    kind: String,
}

async fn seed_source(
    http: &reqwest::Client,
    base: &Url,
    owner: &Client,
    team: &str,
    handle: &str,
) -> String {
    // Seed a nonempty description separately so the header-only assertion
    // exercises the editor rather than using it to prepare its own baseline.
    let response = http
        .post(base.join("api/v4/channels").unwrap())
        .bearer_auth(owner.token())
        .json(&json!({
            "team_id": team, "type": "O", "name": handle,
            "display_name": "Workspace features source",
            "header": INITIAL_HEADER, "purpose": DESCRIPTION,
        }))
        .send()
        .await
        .unwrap_or_else(|_| panic!("request to seed public source failed"));
    assert_eq!(response.status(), StatusCode::CREATED, "seed public source");
    let channel: CreatedChannel = response
        .json()
        .await
        .unwrap_or_else(|_| panic!("public source response has the wrong shape"));
    assert!(
        !channel.id.is_empty()
            && channel.team_id == team
            && channel.name == handle
            && channel.kind == "O",
        "source creation returned a different destination"
    );
    channel.id
}

async fn assert_posting_allowed(client: &Client, team: &str, room: &str, root: &str, label: &str) {
    assert_eq!(
        client.channel_posting_access(team, room, Some(root)).await,
        ChannelPostingAccess {
            top_level: PostingAccess::Allowed,
            reply: Some(PostingAccess::Allowed),
        },
        "{label}: ordinary member posting preflight for the channel and its visible thread"
    );
}

async fn assert_channel_text(client: &Client, team: &str, room: &str, header: &str, purpose: &str) {
    let (_, actual_header, actual_purpose, visibility, _) = client
        .channel_info(team, room)
        .await
        .expect("read back source channel details")
        .expect("reader remains a member of the public source");
    assert_eq!(visibility, ChannelVisibility::Public);
    assert!(actual_header == header, "channel header did not round-trip");
    assert!(
        actual_purpose == purpose,
        "channel description did not round-trip"
    );
}

async fn assert_header_edit(owner: &Client, peer: &Client, team: &str, source: &str) {
    let original = ChannelText {
        header: INITIAL_HEADER.into(),
        purpose: DESCRIPTION.into(),
    };
    let replacement = ChannelText {
        header: "Reviewed workspace checks".into(),
        ..original.clone()
    };
    assert_channel_text(peer, team, source, &original.header, &original.purpose).await;
    let ChannelEdit::Ready(checked) = owner
        .check_channel_edit(team, source, &original, replacement.clone())
        .await
        .expect("preflight header-only change")
    else {
        panic!("the channel owner must get a checked header-only edit");
    };
    assert!(
        matches!(owner.confirm_channel_edit(checked).await, Ok(ChannelEdit::Saved(text)) if text == replacement),
        "confirm must acknowledge both the changed header and preserved description"
    );
    assert_channel_text(peer, team, source, &replacement.header, &original.purpose).await;

    let stale = ChannelText {
        header: "Stale editor header".into(),
        ..original.clone()
    };
    assert!(
        matches!(
            owner
                .check_channel_edit(team, source, &original, stale)
                .await,
            Ok(ChannelEdit::Conflict)
        ),
        "the stale original header must conflict before any write"
    );
    assert_channel_text(peer, team, source, &replacement.header, &original.purpose).await;
}

#[derive(Deserialize)]
struct ReadPost {
    id: String,
    channel_id: String,
    root_id: String,
}

#[tokio::test]
#[ignore = "requires the disposable test-live Mattermost fixture and its two account credentials"]
async fn workspace_forward_posting_access_and_channel_edit_contract() {
    let base =
        Url::parse(&fixture_var("MM_TEST_URL")).unwrap_or_else(|_| panic!("invalid fixture URL"));
    assert!(
        base.scheme() == "http"
            && base.host_str() == Some("127.0.0.1")
            && base.port().is_some_and(|port| port != 0)
            && base.path() == "/"
            && base.username().is_empty()
            && base.password().is_none()
            && base.query().is_none()
            && base.fragment().is_none(),
        "expected the test-live HTTP loopback origin with an explicit port"
    );
    let team = fixture_var("MM_TEST_TEAM");
    let owner_id = fixture_var("MM_TEST_USER_ID_A");
    let peer_id = fixture_var("MM_TEST_USER_ID_B");
    assert!(
        owner_id != peer_id,
        "fixture must supply two distinct accounts"
    );
    let owner_token = fixture_var("MM_TEST_TOKEN_A");
    let peer_token = fixture_var("MM_TEST_TOKEN_B");
    let (owner, peer) = tokio::join!(
        fixture_account(&base, &owner_token, &owner_id, "linden"),
        fixture_account(&base, &peer_token, &peer_id, "river"),
    );
    assert!(
        owner
            .teams()
            .await
            .expect("read fixture teams")
            .iter()
            .any(|entry| entry.id == team && entry.name == "Native Client"),
        "expected the dedicated Native Client fixture team"
    );

    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap_or_else(|_| panic!("build isolated fixture transport"));
    let nonce = Uuid::new_v4().simple().to_string();
    let source = seed_source(&http, &base, &owner, &team, &format!("ws-src-{nonce}")).await;
    let target_handle = format!("ws-dst-{nonce}");
    let target = owner
        .create_channel(
            &team,
            "Workspace features destination",
            &target_handle,
            ChannelVisibility::Public,
        )
        .await
        .expect("create distinct public destination");
    let private = owner
        .create_channel(
            &team,
            "Workspace features private",
            &format!("ws-private-{nonce}"),
            ChannelVisibility::Private,
        )
        .await
        .expect("create private control channel");
    assert!(
        source != target.id && source != private.id && target.id != private.id,
        "fixture channels must have distinct IDs"
    );
    for room in [&source, &target.id] {
        owner
            .add_channel_member(room, &peer_id)
            .await
            .expect("join peer to public fixture channel");
    }

    let root = owner
        .send(
            &source,
            None,
            "Public source root",
            &format!("ws-root-{nonce}"),
        )
        .await
        .expect("seed public root");
    let reply = owner
        .send(
            &source,
            Some(&root.id),
            "Public source reply",
            &format!("ws-reply-{nonce}"),
        )
        .await
        .expect("seed public reply");
    let private_root = owner
        .send(
            &private.id,
            None,
            "Private fixture post",
            &format!("ws-private-{nonce}"),
        )
        .await
        .expect("seed private root");

    // Even the owner who can read the private channel cannot forward from it
    // or receive it as a choice. The nonmember cannot open its post normally.
    let owner_choices = expect_forward(
        owner.forward_targets(&team, &source).await,
        "list owner Forward destinations",
    );
    assert!(
        owner_choices.iter().all(|row| row.id != private.id),
        "a joined private channel must not appear as a Forward destination"
    );
    assert!(
        matches!(
            peer.open_original(&private_root.id).await,
            Err(error) if matches!(error.status(), Some(403 | 404))
        ),
        "the nonmember must not open the private post"
    );

    let peer_choices = expect_forward(
        peer.forward_targets(&team, &source).await,
        "list peer Forward destinations",
    );
    assert!(
        peer_choices
            .iter()
            .all(|row| row.id != private.id && row.id != source)
    );
    let selected = peer_choices
        .iter()
        .find(|row| row.id == target.id)
        .expect("the joined public destination must be listed by exact ID");
    assert!(
        selected.handle == target_handle,
        "destination handle must match the fixture channel"
    );
    assert!(
        matches!(
            owner
                .prepare_forward_link(&team, &ForwardPost::from(&private_root), selected)
                .await,
            Err(ForwardError::Changed)
        ),
        "a readable private source must be ineligible for Forward"
    );

    for (index, (expected_post, expected_root)) in [(&root, ""), (&reply, root.id.as_str())]
        .into_iter()
        .enumerate()
    {
        let visible = peer
            .open_original(&expected_post.id)
            .await
            .expect("read exact public source");
        assert!(
            visible.post.id == expected_post.id
                && visible.post.channel_id == source
                && visible.post.root_id == expected_root
                && visible.team_id == team,
            "the public source must be readable at its exact channel and thread address"
        );
        let link = expect_forward(
            peer.prepare_forward_link(&team, &ForwardPost::from(&visible.post), selected)
                .await,
            "prepare link to the visible public post",
        );
        let expected = base
            .join(&format!("_redirect/pl/{}", expected_post.id))
            .unwrap();
        assert!(
            link == expected.as_str(),
            "permalink must point to the exact root or reply"
        );
        assert!(
            peer.message_id_from_link(&link)
                .expect("parse local permalink")
                == expected_post.id,
            "permalink must resolve to the original post ID"
        );
        let body = format!("{COMMENT}\n\n<{link}>");
        let posted = peer
            .send(
                &target.id,
                None,
                &body,
                &format!("ws-forward-{index}-{nonce}"),
            )
            .await
            .expect("send a top-level link and comment to the public destination");
        let persisted = owner
            .open_original(&posted.id)
            .await
            .expect("read the forwarded message by exact ID");
        assert!(
            persisted.post.id == posted.id
                && persisted.post.channel_id == target.id
                && persisted.post.root_id.is_empty()
                && persisted.post.user_id == peer_id
                && persisted.post.body == body
                && persisted.post.files.is_empty(),
            "the destination must store only the peer's comment and exact permalink"
        );
    }

    let captured = ForwardPost::from(&root);
    let revised = "Revised public fixture root";
    let edited = owner
        .edit_post(&source, &root.id, &root.body, revised)
        .await
        .expect("edit the original after capturing its revision");
    let latest = peer
        .open_original(&root.id)
        .await
        .expect("ordinary read of revised public source");
    assert!(
        edited.body == revised
            && latest.post.id == root.id
            && latest.post.body == revised
            && latest.post.edited_at != root.edited_at,
        "the fresh public read must reflect the written revision"
    );
    assert!(
        matches!(
            peer.prepare_forward_link(&team, &captured, selected).await,
            Err(ForwardError::Changed)
        ),
        "the old source revision must fail even though the post remains readable"
    );

    assert_posting_allowed(&peer, &team, &source, &root.id, "public").await;
    owner
        .add_channel_member(&private.id, &peer_id)
        .await
        .expect("join peer to synthetic private channel");
    let visible_private = peer
        .open_original(&private_root.id)
        .await
        .expect("read private root after joining");
    assert!(
        visible_private.post.id == private_root.id && visible_private.post.channel_id == private.id
    );
    assert_posting_allowed(&peer, &team, &private.id, &private_root.id, "private").await;

    assert_header_edit(&owner, &peer, &team, &source).await;

    // Stock allows a team member to GET a public post without joining its
    // channel. Forward still requires exact channel membership.
    owner
        .remove_channel_member(&source, &peer_id)
        .await
        .expect("remove peer only from the synthetic public source");
    let response = http
        .get(base.join(&format!("api/v4/posts/{}", root.id)).unwrap())
        .bearer_auth(peer.token())
        .send()
        .await
        .unwrap_or_else(|_| panic!("ordinary public-post request failed"));
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "stock nonmember public post read"
    );
    let readable: ReadPost = response
        .json()
        .await
        .unwrap_or_else(|_| panic!("public post response has the wrong shape"));
    assert!(readable.id == root.id && readable.channel_id == source && readable.root_id.is_empty());
    assert!(
        matches!(
            peer.prepare_forward_link(&team, &ForwardPost::from(&latest.post), selected).await,
            Err(ForwardError::Membership { room, error })
                if room == source && matches!(error.status(), Some(403 | 404))
        ),
        "a stock public post read must not count as Forward membership"
    );
}
