use super::*;
use serde_json::json;
use std::{sync::atomic::Ordering, time::Duration};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
    time::timeout,
};

async fn respond(stream: &mut TcpStream, value: serde_json::Value) {
    let value = value.to_string();
    stream.write_all(format!(
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{value}",
        value.len(),
    ).as_bytes()).await.unwrap();
}

async fn request(listener: &TcpListener, path: &str) -> TcpStream {
    let (mut stream, _) = listener.accept().await.unwrap();
    let (headers, _) = super::super::send_tests::request_with_headers(&mut stream).await;
    assert_eq!(
        headers.lines().next().unwrap(),
        format!("GET {path} HTTP/1.1")
    );
    stream
}

#[tokio::test]
async fn channel_edit_preflight_and_readback_cannot_apply_after_navigation() {
    timeout(Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let (client, ()) = tokio::join!(Client::resume(&address, "fixture-token"), async {
            respond(
                &mut request(&listener, "/api/v4/users/me").await,
                json!({"id":"viewer","username":"fixture"}),
            )
            .await;
        });
        let mut ctrl = Controller::default();
        ctrl.install_directory(super::super::tests::directory_fixture(
            "alpha",
            &["old", "new"],
        ));
        ctrl.client = Some(client.unwrap());
        ctrl.workspace.select_room(Some("old".into()));
        let original = ChannelInfo {
            name: "Old".into(),
            header: "old title".into(),
            purpose: "old description".into(),
            visibility: ChannelVisibility::Private,
            muted: None,
        };
        let scope = ctrl.channel_scope(Page::Info);
        ctrl.channels.scope = Some(scope.clone());
        ctrl.channels.view = Panel {
            page: Page::Info,
            info: Some(original),
            ..Panel::default()
        };
        ctrl.channel_action(ctrl.epoch, ctrl.intent, Action::EditInfo("old".into()));

        let draft = ChannelText {
            header: "changed".into(),
            purpose: "old description".into(),
        };
        ctrl.channel_action(
            ctrl.epoch,
            ctrl.intent,
            Action::SaveInfo("old".into(), ctrl.channels.revision, draft.clone()),
        );
        assert!(ctrl.channel_panel().saving);
        respond(
            &mut request(&listener, "/api/v4/channels/old").await,
            json!({
                "id":"old", "team_id":"alpha", "type":"P", "name":"old", "display_name":"Old",
                "header":"old title", "purpose":"old description"
            }),
        )
        .await;
        respond(
            &mut request(
                &listener,
                "/api/v4/channels/old/posts?per_page=1&skipFetchThreads=true",
            )
            .await,
            json!({}),
        )
        .await;
        let mut held = request(&listener, "/api/v4/channels/old/members/viewer").await;
        let edit_revision = ctrl.channels.revision;

        ctrl.intent += 1;
        ctrl.navigation.store(ctrl.intent, Ordering::Release);
        ctrl.workspace.select_room(Some("new".into()));
        ctrl.close_channel_panel_if_moved();
        assert_eq!(ctrl.channel_panel().page, Page::Closed);
        ctrl.channels.scope = Some(ctrl.channel_scope(Page::Info));
        ctrl.channels.view = Panel {
            page: Page::Info,
            info: Some(ChannelInfo {
                name: "New".into(),
                header: "Current header".into(),
                purpose: String::new(),
                visibility: ChannelVisibility::Public,
                muted: None,
            }),
            ..Panel::default()
        };

        respond(&mut held, json!({"channel_id":"old","user_id":"viewer"})).await;
        let job = ctrl.jobs.join_next().await.unwrap().unwrap();
        assert!(matches!(
            &job,
            Job::Channel(Completion::Edit(_, _, Ok(ChannelEdit::Ready(_))))
        ));
        ctrl.complete(job);
        assert!(
            ctrl.jobs.is_empty(),
            "A late preflight must never start a PATCH"
        );

        ctrl.complete_channel(Completion::Edit(
            scope,
            edit_revision,
            Ok(ChannelEdit::Saved(draft)),
        ));
        let shown = ctrl.channel_panel();
        assert_eq!(shown.info.unwrap().header, "Current header");
        assert_eq!(shown.info_edit, InfoEdit::Closed);
    })
    .await
    .unwrap();
}

async fn editing_fixture(listener: &TcpListener) -> Controller {
    let address = format!("http://{}", listener.local_addr().unwrap());
    let (client, ()) = tokio::join!(Client::resume(&address, "fixture-token"), async {
        respond(
            &mut request(listener, "/api/v4/users/me").await,
            json!({"id":"viewer","username":"fixture"}),
        )
        .await;
    });
    let mut ctrl = Controller::default();
    ctrl.install_directory(super::super::tests::directory_fixture("alpha", &["a", "b"]));
    ctrl.client = Some(client.unwrap());
    ctrl.workspace.select_room(Some("a".into()));
    ctrl.live_online = true;
    ctrl.channels.scope = Some(ctrl.channel_scope(Page::Info));
    ctrl.channels.view = Panel {
        page: Page::Info,
        info: Some(ChannelInfo {
            name: "Channel A".into(),
            header: "Original header".into(),
            purpose: "Original description".into(),
            visibility: ChannelVisibility::Private,
            muted: None,
        }),
        ..Panel::default()
    };
    ctrl.channel_action(ctrl.epoch, ctrl.intent, Action::EditInfo("a".into()));
    assert_eq!(ctrl.channel_panel().info_edit, InfoEdit::Editing);
    ctrl
}

fn revoke_neighbor(ctrl: &mut Controller) -> Panel {
    assert!(
        ctrl.live_event(Some(mm_client::LiveEvent::MembershipChanged(Some(
            "b".into()
        ))))
    );
    ctrl.close_channel_panel_if_moved();
    let checking = ctrl.channel_panel();
    assert_eq!(checking.info_edit, InfoEdit::Checking);
    assert!(checking.info.is_none() && checking.info_save_revision.is_none() && checking.loading);
    checking
}

async fn verify_a_metadata(listener: &TcpListener, header: &str) -> TcpStream {
    respond(
        &mut request(listener, "/api/v4/channels/a").await,
        json!({"id":"a", "team_id":"alpha", "type":"P", "name":"a", "display_name":"Channel A",
               "header":header, "purpose":"Original description"}),
    )
    .await;
    request(
        listener,
        "/api/v4/channels/a/posts?per_page=1&skipFetchThreads=true",
    )
    .await
}

async fn verify_a_membership(listener: &TcpListener, header: &str) -> TcpStream {
    let mut content = verify_a_metadata(listener, header).await;
    respond(&mut content, json!({})).await;
    request(listener, "/api/v4/channels/a/members/viewer").await
}

fn changed_fields() -> ChannelText {
    ChannelText {
        header: "My new header".into(),
        purpose: "My new description".into(),
    }
}

#[tokio::test]
async fn channel_edit_neighbor_revocation_rechecks_a_and_fences_the_old_save() {
    timeout(Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut ctrl = editing_fixture(&listener).await;
        let before = ctrl.channel_panel();
        let stale_revision = before.info_save_revision.unwrap();
        let checking = revoke_neighbor(&mut ctrl);
        assert_eq!(checking.info_edit_id, before.info_edit_id);
        respond(
            &mut verify_a_membership(&listener, "Original header").await,
            json!({"user_id":"viewer","channel_id":"a"}),
        )
        .await;
        super::super::send_tests::finish(&mut ctrl).await;

        let restored = ctrl.channel_panel();
        assert_eq!(restored.info_edit, InfoEdit::Editing);
        assert_eq!(restored.info_edit_id, before.info_edit_id);
        assert_ne!(restored.info_save_revision, before.info_save_revision);
        let original = &ctrl.channels.info_editor.as_ref().unwrap().original;
        assert_eq!(original.header, "Original header");
        assert_eq!(original.purpose, "Original description");
        ctrl.channel_action(
            ctrl.epoch,
            ctrl.intent,
            Action::SaveInfo("a".into(), stale_revision, changed_fields()),
        );
        assert!(ctrl.jobs.is_empty(), "an old Save cannot start a preflight");
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn channel_edit_recheck_detects_conflict_against_the_original_baseline() {
    timeout(Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut ctrl = editing_fixture(&listener).await;
        let checking = revoke_neighbor(&mut ctrl);
        respond(
            &mut verify_a_membership(&listener, "Another user changed the header").await,
            json!({"user_id":"viewer","channel_id":"a"}),
        )
        .await;
        super::super::send_tests::finish(&mut ctrl).await;
        let conflict = ctrl.channel_panel();
        assert_eq!(conflict.info_edit, InfoEdit::Conflict);
        assert_eq!(conflict.info_edit_id, checking.info_edit_id);
        assert_eq!(conflict.info_save_revision, None);
        assert_eq!(
            ctrl.channels.info_editor.as_ref().unwrap().original.header,
            "Original header"
        );
        ctrl.channel_action(ctrl.epoch, ctrl.intent, Action::EditInfo("a".into()));
        ctrl.channel_action(
            ctrl.epoch,
            ctrl.intent,
            Action::SaveInfo("a".into(), ctrl.channels.revision, changed_fields()),
        );
        assert!(
            ctrl.jobs.is_empty(),
            "conflict must block even a current-looking Save"
        );
        ctrl.channel_action(ctrl.epoch, ctrl.intent, Action::CancelEditInfo("a".into()));
        assert!(ctrl.channels.info_editor.is_none());
        assert!(ctrl.channel_panel().info_edit_id.is_none());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn channel_edit_evicts_hidden_fields_after_a_denies_content_access() {
    timeout(Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut ctrl = editing_fixture(&listener).await;
        revoke_neighbor(&mut ctrl);
        let mut content = verify_a_metadata(&listener, "Original header").await;
        content
            .write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
        super::super::send_tests::finish(&mut ctrl).await;

        let panel = ctrl.channel_panel();
        assert!(panel.info.is_none() && panel.info_edit_id.is_none());
        assert_eq!(panel.info_edit, InfoEdit::Unavailable);
        assert!(ctrl.channels.info_editor.is_none());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn channel_edit_cannot_restore_an_already_completed_read_after_cancel_revoke_or_new_route() {
    timeout(Duration::from_secs(5), async {
        for change in ["cancel", "revoke-a", "navigation", "account"] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut ctrl = editing_fixture(&listener).await;
            revoke_neighbor(&mut ctrl);
            respond(
                &mut verify_a_membership(&listener, "Original header").await,
                json!({"user_id":"viewer","channel_id":"a"}),
            )
            .await;
            let result = ctrl.jobs.join_next().await.unwrap().unwrap();
            assert!(matches!(
                &result,
                Job::Channel(Completion::Read(_, _, _, Ok(Results::Info(Some(_)))))
            ));
            match change {
                "cancel" => {
                    ctrl.channel_action(ctrl.epoch, ctrl.intent, Action::CancelEditInfo("a".into()))
                }
                "revoke-a" => {
                    ctrl.live_event(Some(mm_client::LiveEvent::MembershipChanged(Some(
                        "a".into(),
                    ))));
                    ctrl.close_channel_panel_if_moved();
                }
                "navigation" => {
                    ctrl.navigation.store(ctrl.intent + 1, Ordering::Release);
                    ctrl.close_channel_panel_if_moved();
                }
                "account" => ctrl.reset(),
                _ => unreachable!(),
            }
            ctrl.complete(result);
            let after = ctrl.channel_panel();
            assert!(
                after.info.is_none() && after.info_edit_id.is_none(),
                "{change}"
            );
            assert!(ctrl.channels.info_editor.is_none(), "{change}");
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn channel_edit_a_recheck_never_commits_a_preflight_from_before_neighbor_revocation() {
    timeout(Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut ctrl = editing_fixture(&listener).await;
        let old_stamp = ctrl.channel_panel().info_save_revision.unwrap();
        ctrl.channel_action(
            ctrl.epoch,
            ctrl.intent,
            Action::SaveInfo("a".into(), old_stamp, changed_fields()),
        );
        respond(
            &mut verify_a_membership(&listener, "Original header").await,
            json!({"user_id":"viewer","channel_id":"a"}),
        )
        .await;
        let late = ctrl.jobs.join_next().await.unwrap().unwrap();
        assert!(matches!(
            &late,
            Job::Channel(Completion::Edit(_, _, Ok(ChannelEdit::Ready(_))))
        ));

        revoke_neighbor(&mut ctrl);
        respond(
            &mut verify_a_membership(&listener, "Original header").await,
            json!({"user_id":"viewer","channel_id":"a"}),
        )
        .await;
        super::super::send_tests::finish(&mut ctrl).await;
        ctrl.complete(late);
        assert!(
            ctrl.jobs.is_empty(),
            "restoring read access cannot authorize a stale PATCH"
        );
        let restored = ctrl.channel_panel();
        assert_eq!(restored.info_edit, InfoEdit::Editing);
        assert!(!restored.saving);
        assert_ne!(restored.info_save_revision, Some(old_stamp));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn channel_edit_transient_recheck_keeps_fields_hidden_until_user_retries() {
    timeout(Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut ctrl = editing_fixture(&listener).await;
        let checking = revoke_neighbor(&mut ctrl);
        let mut content = verify_a_metadata(&listener, "Original header").await;
        content.write_all(b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").await.unwrap();
        super::super::send_tests::finish(&mut ctrl).await;
        let hidden = ctrl.channel_panel();
        assert_eq!(hidden.info_edit_id, checking.info_edit_id);
        assert_eq!(hidden.info_edit, InfoEdit::Checking);
        assert!(hidden.info.is_none() && hidden.info_save_revision.is_none() && !hidden.loading);
        ctrl.channel_action(ctrl.epoch, ctrl.intent, Action::RetryEditInfo("a".into()));
        respond(
            &mut verify_a_membership(&listener, "Original header").await,
            json!({"user_id":"viewer","channel_id":"a"}),
        ).await;
        super::super::send_tests::finish(&mut ctrl).await;
        assert_eq!(ctrl.channel_panel().info_edit_id, checking.info_edit_id);
        assert_eq!(ctrl.channel_panel().info_edit, InfoEdit::Editing);
        assert!(ctrl.jobs.is_empty());
    }).await.unwrap();
}
