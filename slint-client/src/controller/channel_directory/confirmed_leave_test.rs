use super::*;
use crate::{
    ChannelDirectory, PostRow, Postroom, RoomRow, Ui, filter_rooms, render,
    workspace::{Destination, Draft},
};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tokio::{io::AsyncWriteExt, net::TcpListener, time::timeout};

#[tokio::test]
async fn confirmed_leave_redacts_the_visible_room_while_navigation_is_pending() {
    i_slint_backend_testing::init_no_event_loop();
    // Authenticate against a synthetic loopback profile. Channel and route
    // completions below are driven explicitly, with no websocket events.
    let client = timeout(Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        let fixture = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (request, _) = super::super::send_tests::request_with_headers(&mut stream).await;
            assert!(request.starts_with("GET /api/v4/users/me HTTP/1.1"));
            let body = r#"{"id":"fixture-user","username":"fixture"}"#;
            stream.write_all(format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ).as_bytes()).await.unwrap();
        };
        let ((), client) = tokio::join!(fixture, Client::resume(&server, "fixture-token"));
        client.unwrap()
    }).await.unwrap();

    for (switch_team, show_other_team) in [(false, false), (true, false), (true, true)] {
        let mut controller = Controller {
            client: Some(client.clone()),
            ..Controller::default()
        };
        controller.install_directory(super::super::tests::directory_fixture(
            "alpha",
            &["private", "sibling"],
        ));
        controller.favorites = Some(vec!["private".into(), "sibling".into()]);
        let draft = |room: &str| Destination {
            room: room.into(),
            root: None,
        };
        for (room, value) in [
            ("private", "Private draft"),
            ("sibling", "Sibling draft"),
            ("other", "Other draft"),
        ] {
            controller.workspace.drafts.entries.insert(
                draft(room),
                Draft {
                    text: value.into(),
                    edit: 1,
                },
            );
        }
        controller
            .workspace
            .posts
            .push(super::super::tests::history_post(
                "private-post",
                1,
                "private",
            ));
        controller.channels.scope = Some(controller.channel_scope(Page::Members));
        controller.channels.view.page = Page::Members;
        controller.channels.write = true;
        let leave = Completion::Write(
            controller.channels.scope.clone().unwrap(),
            controller.channels.revision,
            Ok(Change::Left("private".into())),
        );
        controller.channels.close();
        controller.channels.scope = Some(controller.channel_scope(Page::Info));
        controller.channels.view.page = Page::Info;
        controller.install_channel_page(
            0,
            Results::Info(Some(ChannelInfo {
                name: "Private channel".into(),
                header: "Private header".into(),
                purpose: "Private description".into(),
                visibility: ChannelVisibility::Private,
                muted: None,
            })),
        );

        let ui = Postroom::new().unwrap();
        ui.set_rooms(ModelRc::new(VecModel::<RoomRow>::default()));
        ui.on_filter_rooms(filter_rooms);
        ui.set_posts(ModelRc::new(VecModel::<PostRow>::default()));
        let state = Ui::default();
        let show = |controller: &Controller| {
            render(
                &ui,
                &state,
                &controller.navigation,
                &controller.visibility,
                Arc::new(controller.snapshot()),
            );
        };
        show(&controller);
        let directory = ui.global::<ChannelDirectory>();
        assert_eq!(directory.get_info().header, "Private header");
        assert_eq!(ui.get_posts().row_data(0).unwrap().id, "private-post");
        assert_eq!(ui.get_draft(), "Private draft");
        if switch_team {
            controller.navigation.store(1, Ordering::Release);
            assert!(controller.accept_navigation(controller.epoch, 1));
            controller.select_team("beta".into());
            controller
                .install_directory(super::super::tests::directory_fixture("beta", &["other"]));
            controller
                .workspace
                .posts
                .push(super::super::tests::history_post("other-post", 2, "other"));
            if show_other_team {
                show(&controller);
                assert_eq!(ui.get_selected_room(), "other");
            }
        }
        controller.navigation.store(2, Ordering::Release);
        controller.open_original(2, "held-notification".into(), false);

        let membership = controller.membership_revision;
        controller.complete(Job::Channel(leave));
        show(&controller);

        assert!(directory.get_page().is_empty());
        assert!(directory.get_info().header.is_empty() && directory.get_info().purpose.is_empty());
        assert_eq!(
            controller.workspace.drafts.entries[&draft("sibling")].text,
            "Sibling draft"
        );
        assert_eq!(
            controller.workspace.drafts.entries[&draft("other")].text,
            "Other draft"
        );
        if show_other_team {
            assert_eq!(ui.get_selected_room(), "other");
            assert_eq!(ui.get_posts().row_data(0).unwrap().id, "other-post");
            assert_eq!(ui.get_draft(), "Other draft");
        } else {
            assert!(ui.get_selected_room().is_empty());
            assert_eq!(ui.get_posts().row_count(), 0);
            assert!(ui.get_draft().is_empty());
            assert_eq!(ui.get_rooms().row_data(0).unwrap().id, "sibling");
            assert_eq!(ui.get_rooms().row_count(), 1);
            assert_eq!(state.lock().unwrap().view.favorites, ["sibling"]);
        }
        assert_eq!(controller.membership_revision, membership + 1);
        assert_eq!(
            controller.denied.get("private").map(String::as_str),
            Some("alpha")
        );
    }
}
