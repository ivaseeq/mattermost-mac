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
            info_edit: InfoEdit::Editing,
            ..Panel::default()
        };

        let draft = ChannelText {
            header: "changed".into(),
            purpose: "old description".into(),
        };
        ctrl.channel_action(
            ctrl.epoch,
            ctrl.intent,
            Action::SaveInfo("old".into(), draft.clone()),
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
