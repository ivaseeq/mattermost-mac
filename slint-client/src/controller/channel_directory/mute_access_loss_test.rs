use super::*;
use crate::{
    ChannelDirectory, MediaPreview, PostActions, PostLinks, PostRow, Postroom, RoomRow, Ui,
    filter_rooms, media, render, rich_body,
};
use serde_json::{Value, json};
use slint::{ComponentHandle, Image, Model, ModelRc, SharedPixelBuffer, VecModel};
use std::{sync::atomic::Ordering, time::Duration};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
    sync::oneshot,
    time::timeout,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Probe {
    BeforePut,
    AfterAck,
    Info,
    PutRejected,
}

async fn accept(listener: &TcpListener, expected: &str) -> TcpStream {
    let (mut stream, _) = listener.accept().await.unwrap();
    let (headers, body) = super::super::send_tests::request_with_headers(&mut stream).await;
    assert_eq!(
        headers.lines().next().unwrap(),
        format!("{expected} HTTP/1.1")
    );
    if expected.starts_with("PUT ") {
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap(),
            json!({"mark_unread":"mention"})
        );
    }
    stream
}

async fn respond(mut stream: TcpStream, status: &str, value: Value) {
    let body = value.to_string();
    stream.write_all(format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ).as_bytes()).await.unwrap();
}

#[tokio::test]
async fn channel_membership_404_hides_info_timeline_preview_and_copy_before_directory() {
    i_slint_backend_testing::init_no_event_loop();
    for probe in [
        Probe::BeforePut,
        Probe::AfterAck,
        Probe::Info,
        Probe::PutRejected,
    ] {
        timeout(Duration::from_secs(5), async {
            const GET_MEMBER: &str = "GET /api/v4/channels/private/members/viewer";
            const PUT_MUTE: &str = "PUT /api/v4/channels/private/members/viewer/notify_props";
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = format!("http://{}/", listener.local_addr().unwrap());
            let (held_directory, directory_started) = oneshot::channel();
            let (finish_directory, directory_may_finish) = oneshot::channel();
            let fixture = tokio::spawn(async move {
                respond(accept(&listener, "GET /api/v4/users/me").await, "200 OK",
                    json!({"id":"viewer","username":"fixture"})).await;
                let directory = accept(&listener, "GET /api/v4/users/me/teams").await;
                held_directory.send(()).unwrap();
                if probe == Probe::Info {
                    respond(accept(&listener, "GET /api/v4/channels/private").await, "200 OK",
                        json!({"id":"private","team_id":"alpha","type":"P","name":"private","display_name":"Private"})).await;
                    respond(accept(&listener, "GET /api/v4/channels/private/posts?per_page=1&skipFetchThreads=true").await,
                        "200 OK", json!({})).await;
                }
                if matches!(probe, Probe::AfterAck | Probe::PutRejected) {
                    respond(accept(&listener, GET_MEMBER).await, "200 OK",
                        json!({"channel_id":"private","user_id":"viewer","notify_props":{"mark_unread":"all"}})).await;
                    let write = accept(&listener, PUT_MUTE).await;
                    if probe == Probe::PutRejected {
                        // The mutation endpoint can return the same HTTP status
                        // without proving the member is absent.
                        respond(write, "404 Not Found", json!({})).await;
                    } else {
                        respond(write, "200 OK", json!({"status":"OK"})).await;
                    }
                }
                if probe != Probe::PutRejected {
                    respond(accept(&listener, GET_MEMBER).await, "404 Not Found", json!({})).await;
                }
                directory_may_finish.await.unwrap();
                drop(directory);
            });

            let mut controller = Controller {
                client: Some(Client::resume(&address, "fixture-token").await.unwrap()),
                ..Controller::default()
            };
            let directory = super::super::tests::directory_fixture("alpha", &["private"]);
            controller.workspace.teams = directory.teams;
            controller.workspace.selection.team = directory.selected;
            controller.workspace.install_rooms(directory.rooms);
            let mut post = super::super::tests::history_post("private-post", 1, "private");
            post.files.push(mm_client::FileInfo {
                id: "private-image".into(),
                name: "private.png".into(),
                size: Some(4),
                mime_type: Some("image/png".into()),
            });
            controller.workspace.posts.push(post);
            controller.channels.scope = Some(controller.channel_scope(Page::Info));
            controller.channels.view.page = Page::Info;
            controller.channels.view.info = Some(ChannelInfo {
                name: "Private".into(),
                header: "Private header".into(),
                purpose: String::new(),
                visibility: ChannelVisibility::Private,
                muted: Some(false),
            });
            controller.refresh_directory();
            directory_started.await.unwrap();
            let directory_id = controller.directory_id;
            let revision = controller.membership_revision;

            let ui = Postroom::new().unwrap();
            let state = Ui::default();
            rich_body::wire(&ui);
            ui.set_rooms(ModelRc::new(VecModel::<RoomRow>::default()));
            ui.on_filter_rooms(filter_rooms);
            ui.set_posts(ModelRc::new(VecModel::<PostRow>::default()));
            media::wire_preview(
                &ui, tokio::runtime::Handle::current(), state.clone(),
                controller.slot.clone(), controller.navigation.clone(),
            );
            let show = |controller: &Controller| render(
                &ui, &state, &controller.navigation, &controller.visibility,
                Arc::new(controller.snapshot()),
            );
            show(&controller);
            let info = ui.global::<ChannelDirectory>();
            let links = ui.global::<PostLinks>();
            let preview = ui.global::<MediaPreview>();
            let copy_revision = || ui.global::<PostActions>().get_access_revision();
            let shown = ui.get_posts().row_data(0).unwrap();
            assert_eq!(info.get_info().header, "Private header");
            assert!(links.invoke_copy_message_text(shown.id.clone(), copy_revision(), shown.formatted.clone()));
            preview.set_post(shown.id.clone());
            preview.set_file("private-image".into());
            preview.set_name("private.png".into());
            preview.set_pixels(Image::from_rgba8(SharedPixelBuffer::new(1, 1)));
            preview.set_state("ready".into());
            assert_eq!(preview.get_pixels().size().width, 1);

            let action = if probe == Probe::Info {
                Action::Show(Page::Info)
            } else {
                Action::SetMuted("private".into(), true)
            };
            controller.channel_action(controller.epoch, controller.intent, action);
            if probe == Probe::BeforePut {
                // A newer route is pending while the denied room is still rendered.
                controller.navigation.store(1, Ordering::Release);
            }
            super::super::send_tests::finish(&mut controller).await;
            controller.close_channel_panel_if_moved();
            show(&controller);

            let can_copy = links.invoke_copy_message_text(shown.id, copy_revision(), shown.formatted);
            assert!(info.get_info().header.is_empty(), "{probe:?}");
            if probe == Probe::PutRejected {
                assert_eq!(controller.directory_id, directory_id);
                assert_eq!(controller.membership_revision, revision);
                assert!(!controller.denied.contains_key("private"));
                assert_eq!(ui.get_selected_room(), "private");
                assert_eq!(ui.get_posts().row_count(), 1);
                assert!(can_copy);
            } else {
                assert_ne!(controller.directory_id, directory_id);
                assert_eq!(controller.membership_revision, revision + 1);
                assert_eq!(controller.denied.get("private").map(String::as_str), Some("alpha"));
                assert!(info.get_page().is_empty());
                assert!(ui.get_selected_room().is_empty());
                assert_eq!(ui.get_posts().row_count(), 0);
                assert!(preview.get_file().is_empty() && preview.get_name().is_empty());
                assert_eq!(preview.get_pixels().size().width, 0);
                assert!(!can_copy, "{probe:?}");
            }
            finish_directory.send(()).unwrap();
            fixture.await.unwrap();
        }).await.unwrap();
    }
}
