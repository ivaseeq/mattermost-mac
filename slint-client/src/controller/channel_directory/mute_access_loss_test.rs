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
async fn original_directory_cannot_restore_a_denied_neighbor_after_its_probe_finishes() {
    use crate::controller::Command;
    use mm_client::LiveEvent;

    i_slint_backend_testing::init_no_event_loop();
    timeout(Duration::from_secs(5), async {
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", server.local_addr().unwrap());
        let (client, ()) = tokio::join!(Client::resume(&url, "fixture"), async {
            respond(
                accept(&server, "GET /api/v4/users/me").await,
                "200 OK",
                json!({"id":"viewer", "username":"fixture"}),
            )
            .await;
        });
        let mut ctrl = Controller::default();
        ctrl.install_directory(super::super::tests::directory_fixture(
            "alpha",
            &["private", "source", "removed"],
        ));
        ctrl.client = Some(client.unwrap());
        let scope = ctrl.channel_scope(Page::Info);
        ctrl.workspace.select_room(Some("source".into()));
        // Only the target of this new, independently authorized route can
        // regain access. Never clear all denials on a successful navigation.
        Arc::make_mut(&mut ctrl.denied).insert("neighbor".into(), "alpha".into());
        ctrl.live_event(Some(LiveEvent::MembershipChanged(Some("removed".into()))));
        ctrl.complete_channel(Completion::Write(scope, 0, Ok(Change::Muted(None))));
        let probe = accept(&server, "GET /api/v4/channels/private/members/viewer").await;
        assert!(ctrl.denied.contains_key("private"));

        // A distinct post opens while the exact membership recheck is pending.
        ctrl.navigation.store(1, Ordering::Release);
        ctrl.command(Command::OpenOriginal(ctrl.epoch, 1, "target".into(), false));
        respond(
            accept(&server, "GET /api/v4/posts/target").await,
            "200 OK",
            json!({"id":"target","channel_id":"neighbor","user_id":"viewer",
                   "create_at":1,"message":"Visible post"}),
        )
        .await;
        let channel =
            |id: &str| json!({"id":id, "name":id, "display_name":id, "type":"P","team_id":"alpha"});
        let mut members = None;
        for _ in 0..7 {
            let (mut conn, _) = server.accept().await.unwrap();
            let (headers, _) = super::super::send_tests::request_with_headers(&mut conn).await;
            let path = headers.split_whitespace().nth(1).unwrap();
            let body = match path {
                "/api/v4/channels/neighbor" => channel("neighbor"),
                path if path.starts_with("/api/v4/channels/neighbor/posts?") => {
                    json!({"posts":{}, "order":[]})
                }
                "/api/v4/channels/neighbor/members/viewer" => {
                    json!({"channel_id":"neighbor","user_id":"viewer"})
                }
                "/api/v4/users/me/teams" => {
                    json!([{"id":"alpha","name":"alpha","display_name":"Alpha"}])
                }
                "/api/v4/users/me/channels" => {
                    json!([channel("private"), channel("neighbor"), channel("source")])
                }
                "/api/v4/users/me/teams/alpha/channels/members" => {
                    members = Some(conn);
                    continue;
                }
                _ => panic!("unexpected request {path}"),
            };
            respond(conn, "200 OK", body).await;
        }
        // The stale list already contains A. Complete the denial while the
        // second half of the directory is blocked, then allow C to open.
        respond(probe, "404 Not Found", json!({})).await;
        super::super::send_tests::finish(&mut ctrl).await;
        assert!(ctrl.denied.contains_key("private"));
        assert!(ctrl.open_job.is_some());
        respond(
            members.unwrap(),
            "200 OK",
            json!([{"channel_id":"neighbor"}]),
        )
        .await;
        super::super::send_tests::finish(&mut ctrl).await;
        let ui = Postroom::new().unwrap();
        ui.set_rooms(ModelRc::new(VecModel::<RoomRow>::default()));
        ui.on_filter_rooms(filter_rooms);
        ui.set_posts(ModelRc::new(VecModel::<PostRow>::default()));
        render(
            &ui,
            &Ui::default(),
            &ctrl.navigation,
            &ctrl.visibility,
            Arc::new(ctrl.snapshot()),
        );
        assert_eq!(ui.get_selected_room(), "neighbor");
        assert_eq!(ui.get_posts().row_data(0).unwrap().id, "target");
        assert!(!ctrl.denied.contains_key("neighbor"));
        assert!(ctrl.denied.contains_key("private"));
        assert_eq!(
            ui.get_rooms()
                .iter()
                .map(|room| room.id.to_string())
                .collect::<Vec<_>>(),
            ["neighbor", "source"]
        );
        assert!(!ctrl.workspace.known_rooms.contains("private"));
    })
    .await
    .unwrap();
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
                tokio::sync::mpsc::unbounded_channel().0,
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

#[tokio::test]
async fn delayed_mute_404_retires_its_room_after_a_different_room_changes() {
    use crate::workspace::{Destination, Draft};
    use mm_client::LiveEvent;

    i_slint_backend_testing::init_no_event_loop();
    for (rejoined, revoked_again) in [(false, false), (true, false), (true, true)] {
        timeout(Duration::from_secs(5), async {
            const MEMBER: &str = "GET /api/v4/channels/private/members/viewer";
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = format!("http://{}/", listener.local_addr().unwrap());
            let (preflight_started, held_preflight) = oneshot::channel();
            let (release_preflight, reply_preflight) = oneshot::channel();
            let (recheck_started, held_recheck) = oneshot::channel();
            let (release_recheck, reply_recheck) = oneshot::channel();
            let (finish_fixture, finished) = oneshot::channel();
            let fixture = tokio::spawn(async move {
                respond(
                    accept(&listener, "GET /api/v4/users/me").await,
                    "200 OK",
                    json!({"id":"viewer", "username":"fixture"}),
                )
                .await;
                let preflight = accept(&listener, MEMBER).await;
                preflight_started.send(()).unwrap();
                reply_preflight.await.unwrap();
                respond(preflight, "404 Not Found", json!({})).await;
                // Keep fallback history in flight. Only the exact fresh
                // membership request can complete before the assertions.
                let mut history = Vec::new();
                let recheck = loop {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let (headers, _) =
                        super::super::send_tests::request_with_headers(&mut stream).await;
                    let request = headers.lines().next().unwrap();
                    if request == format!("{MEMBER} HTTP/1.1") {
                        break stream;
                    }
                    assert!(
                        request.starts_with("GET /api/v4/channels/neighbor/posts"),
                        "{request}"
                    );
                    history.push(stream);
                };
                recheck_started.send(()).unwrap();
                reply_recheck.await.unwrap();
                if rejoined {
                    respond(
                        recheck,
                        "200 OK",
                        json!({"channel_id":"private", "user_id":"viewer"}),
                    )
                    .await;
                } else {
                    respond(recheck, "404 Not Found", json!({})).await;
                }
                finished.await.unwrap();
                drop(history);
            });

            let mut controller = Controller {
                client: Some(Client::resume(&address, "fixture-token").await.unwrap()),
                epoch: 5,
                ..Controller::default()
            };
            let directory = super::super::tests::directory_fixture(
                "alpha",
                &["private", "removed", "neighbor"],
            );
            controller.workspace.teams = directory.teams;
            controller.workspace.selection.team = directory.selected;
            controller.workspace.install_rooms(directory.rooms);
            for id in ["private", "neighbor"] {
                controller.workspace.drafts.entries.insert(
                    Destination {
                        room: id.into(),
                        root: None,
                    },
                    Draft {
                        text: format!("Draft for {id}"),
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
            controller.channels.scope = Some(controller.channel_scope(Page::Info));
            controller.channels.view.page = Page::Info;
            controller.channels.view.info = Some(ChannelInfo {
                name: "Private".into(),
                header: "Private header".into(),
                purpose: String::new(),
                visibility: ChannelVisibility::Private,
                muted: Some(false),
            });
            let ui = Postroom::new().unwrap();
            let state = Ui::default();
            rich_body::wire(&ui);
            ui.set_rooms(ModelRc::new(VecModel::<RoomRow>::default()));
            ui.on_filter_rooms(filter_rooms);
            ui.set_posts(ModelRc::new(VecModel::<PostRow>::default()));
            let show = |controller: &Controller| {
                render(
                    &ui,
                    &state,
                    &controller.navigation,
                    &controller.visibility,
                    Arc::new(controller.snapshot()),
                )
            };
            show(&controller);
            let links = ui.global::<PostLinks>();
            let copy_revision = || ui.global::<PostActions>().get_access_revision();
            let post = ui.get_posts().row_data(0).unwrap();
            assert!(links.invoke_copy_message_text(
                post.id.clone(),
                copy_revision(),
                post.formatted.clone()
            ));

            controller.channel_action(
                controller.epoch,
                controller.intent,
                Action::SetMuted("private".into(), true),
            );
            held_preflight.await.unwrap();
            controller.channel_action(
                controller.epoch,
                controller.intent,
                Action::Show(Page::Closed),
            );
            controller.live_event(Some(LiveEvent::MembershipChanged(Some("removed".into()))));
            assert!(!controller.denied.contains_key("private"));
            // A queued completion from another account must be ignored even
            // if the selected room and membership revision match.
            let mut old = controller.channel_scope(Page::Info);
            old.epoch -= 1;
            controller.complete_channel(Completion::Write(old, 0, Ok(Change::Muted(None))));
            assert!(controller.channels.write && !controller.denied.contains_key("private"));

            release_preflight.send(()).unwrap();
            super::super::send_tests::finish(&mut controller).await;
            show(&controller);
            assert!(!controller.channels.write);
            assert!(
                controller.denied.contains_key("private")
                    && controller.denied.contains_key("removed")
            );
            assert_eq!(ui.get_selected_room(), "neighbor");
            assert_eq!(ui.get_rooms().row_count(), 1);
            assert_eq!(ui.get_posts().row_count(), 0);
            assert!(!links.invoke_copy_message_text(post.id, copy_revision(), post.formatted));
            assert_eq!(ui.get_draft(), "Draft for neighbor");
            assert_eq!(
                controller.workspace.drafts.entries[&Destination {
                    room: "private".into(),
                    root: None
                }]
                    .text,
                "Draft for private"
            );
            assert!(ui.global::<ChannelDirectory>().get_page().is_empty());

            held_recheck.await.unwrap();
            let MembershipRecheck::Pending(revision) =
                controller.channels.membership_rechecks["private"]
            else {
                panic!("expected a pending membership recheck");
            };
            controller.complete_channel(Completion::MembershipRechecked {
                epoch: controller.epoch,
                revision: revision.wrapping_sub(1),
                room: "private".into(),
                result: Ok(()),
            });
            assert_eq!(
                controller.channels.membership_rechecks.get("private"),
                Some(&MembershipRecheck::Pending(revision))
            );
            controller.install_directory(super::super::tests::directory_fixture(
                "alpha",
                &["neighbor", "private"],
            ));
            assert!(controller.denied.contains_key("private"));
            assert!(
                controller
                    .workspace
                    .rooms
                    .iter()
                    .all(|room| room.id != "private")
            );
            let changed_room = if revoked_again {
                "private"
            } else {
                "unrelated"
            };
            controller.live_event(Some(LiveEvent::MembershipChanged(Some(
                changed_room.into(),
            ))));
            let invalidation = controller.directory_id;
            release_recheck.send(()).unwrap();
            // The membership event can cancel the favorites read started by
            // install_directory. As in the run loop, drain cancelled jobs,
            // but require the actual HTTP recheck to complete successfully.
            loop {
                match controller.jobs.join_next().await.expect("membership probe") {
                    Err(error) => assert!(error.is_cancelled(), "{error}"),
                    Ok(job) => {
                        let Job::Channel(Completion::MembershipRechecked {
                            room,
                            result,
                            revision: received,
                            ..
                        }) = &job
                        else {
                            panic!("unexpected job ahead of the membership probe")
                        };
                        assert_eq!(room, "private");
                        assert_eq!(*received, revision);
                        if rejoined {
                            assert!(result.is_ok());
                        } else {
                            assert_eq!(result.unwrap_err().status(), Some(404));
                        }
                        controller.complete(job);
                        break;
                    }
                }
            }
            if rejoined && !revoked_again {
                // The proof retires a concurrent catalog read. The next
                // authoritative directory can list A again with fresh rows.
                assert_ne!(controller.directory_id, invalidation);
                assert!(controller.denied.contains_key("private"));
                assert!(ui.get_rooms().iter().all(|room| room.id != "private"));
                controller.install_directory(super::super::tests::directory_fixture(
                    "alpha",
                    &["neighbor", "private"],
                ));
                show(&controller);
                assert!(!controller.denied.contains_key("private"));
                assert!(ui.get_rooms().iter().any(|room| room.id == "private"));
                assert_eq!(ui.get_selected_room(), "neighbor");
            } else {
                assert!(controller.denied.contains_key("private"));
                assert_eq!(controller.directory_id, invalidation);
            }
            finish_fixture.send(()).unwrap();
            fixture.await.unwrap();
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn transient_membership_failure_retries_only_after_a_fresh_matching_directory() {
    use mm_client::LiveEvent;
    use tokio::time::Instant;

    timeout(Duration::from_secs(5), async {
        const MEMBER: &str = "GET /api/v4/channels/private/members/viewer";
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}/", listener.local_addr().unwrap());
        let (observed, mut requests) = tokio::sync::mpsc::channel(3);
        let fixture = tokio::spawn(async move {
            respond(
                accept(&listener, "GET /api/v4/users/me").await,
                "200 OK",
                json!({"id":"viewer", "username":"fixture"}),
            )
            .await;
            for status in [
                "503 Service Unavailable",
                "503 Service Unavailable",
                "200 OK",
                "403 Forbidden",
                "404 Not Found",
            ] {
                let stream = accept(&listener, MEMBER).await;
                let (release, respond_now) = oneshot::channel();
                observed.send(release).await.unwrap();
                respond_now.await.unwrap();
                respond(
                    stream,
                    status,
                    json!({"channel_id":"private", "user_id":"viewer"}),
                )
                .await;
            }
        });
        let mut controller = Controller {
            client: Some(Client::resume(&address, "fixture-token").await.unwrap()),
            epoch: 5,
            // Keep an unrelated Favorites operation in flight throughout.
            favorite_pending: true,
            ..Controller::default()
        };
        let room_list = super::super::tests::directory_fixture("alpha", &["private", "neighbor"]);
        controller.workspace.teams = room_list.teams;
        controller.workspace.selection.team = room_list.selected;
        controller.workspace.replace_rooms(room_list.rooms);
        controller.workspace.select_room(Some("neighbor".into()));
        let mut mute_scope = controller.channel_scope(Page::Info);
        mute_scope.selection.room = Some("private".into());
        controller.live_event(Some(LiveEvent::MembershipChanged(Some(
            "different-room".into(),
        ))));
        controller.complete_channel(Completion::Write(mute_scope, 0, Ok(Change::Muted(None))));
        let install = |controller: &mut Controller, team, rooms: &[&str]| {
            controller.complete(Job::Directory(
                controller.epoch,
                controller.directory_id,
                Ok(super::super::tests::directory_fixture(team, rooms)),
            ));
        };
        let complete_probe = async |controller: &mut Controller, status: Option<u16>| {
            let job = controller.jobs.join_next().await.unwrap().unwrap();
            let Job::Channel(Completion::MembershipRechecked { room, result, .. }) = &job else {
                panic!("expected the exact HTTP membership probe")
            };
            assert_eq!(room, "private");
            assert_eq!(
                result.as_ref().err().and_then(|error| error.status()),
                status
            );
            controller.complete(job);
        };
        let expire_cooldown = |controller: &mut Controller| {
            let Some(MembershipRecheck::Retry { not_before, .. }) =
                controller.channels.membership_rechecks.get_mut("private")
            else {
                panic!("temporary failure must leave an eligible retry")
            };
            *not_before = Instant::now();
        };

        for _ in 0..2 {
            requests.recv().await.unwrap().send(()).unwrap();
            complete_probe(&mut controller, Some(503)).await;
            let failed_directory = controller.directory_id;
            assert!(controller.denied.contains_key("private"));
            assert!(controller.jobs.is_empty());
            expire_cooldown(&mut controller);
            install(&mut controller, "alpha", &["private", "neighbor"]);
            assert_eq!(controller.directory_id, failed_directory);
            assert!(
                controller.jobs.is_empty(),
                "directory already in flight at failure"
            );
            let Some(MembershipRecheck::Retry { not_before, .. }) =
                controller.channels.membership_rechecks.get_mut("private")
            else {
                panic!("overlapping directory must preserve retry state")
            };
            *not_before = Instant::now() + super::super::DIRECTORY_REFRESH;
            controller.directory_id += 1;
            install(&mut controller, "alpha", &["private", "neighbor"]);
            assert!(controller.jobs.is_empty(), "retry delay must still apply");
            expire_cooldown(&mut controller);
            controller.directory_id += 1;
            let wrong_team = super::super::tests::directory_fixture("beta", &["private"]);
            controller.apply_directory_membership("beta", &wrong_team.rooms);
            assert!(controller.jobs.is_empty(), "another team's directory");
            install(&mut controller, "alpha", &["neighbor"]);
            assert!(
                controller.jobs.is_empty(),
                "directory omits the denied room"
            );
            controller.directory_id += 1;
            install(&mut controller, "alpha", &["private", "neighbor"]);
            assert!(controller.denied.contains_key("private"));
            assert!(
                controller
                    .workspace
                    .rooms
                    .iter()
                    .all(|room| room.id != "private")
            );
            controller.directory_id += 1;
            install(&mut controller, "alpha", &["private", "neighbor"]);
            assert_eq!(
                controller.jobs.len(),
                1,
                "overlapping refreshes share one probe"
            );
        }
        let MembershipRecheck::Pending(revision) =
            controller.channels.membership_rechecks["private"]
        else {
            panic!("expected the healthy retry in flight");
        };
        controller.complete_channel(Completion::MembershipRechecked {
            epoch: controller.epoch - 1,
            revision,
            room: "private".into(),
            result: Ok(()),
        });
        assert_eq!(
            controller.channels.membership_rechecks.get("private"),
            Some(&MembershipRecheck::Pending(revision)),
        );
        requests.recv().await.unwrap().send(()).unwrap();
        complete_probe(&mut controller, None).await;
        assert!(controller.denied.contains_key("private"));
        install(&mut controller, "alpha", &["private", "neighbor"]);
        assert!(!controller.denied.contains_key("private"));
        assert!(
            controller
                .workspace
                .rooms
                .iter()
                .any(|room| room.id == "private")
        );
        assert_eq!(
            controller.workspace.selection.room.as_deref(),
            Some("neighbor")
        );
        assert!(
            controller.jobs.is_empty(),
            "healthy catalogs make no membership probes"
        );

        for status in [403, 404] {
            let mut old = controller.channel_scope(Page::Info);
            old.selection.room = Some("private".into());
            controller.live_event(Some(LiveEvent::MembershipChanged(Some(
                "different-room".into(),
            ))));
            controller.complete_channel(Completion::Write(old, 0, Ok(Change::Muted(None))));
            requests.recv().await.unwrap().send(()).unwrap();
            complete_probe(&mut controller, Some(status)).await;
            controller.directory_id += 1;
            install(&mut controller, "alpha", &["private", "neighbor"]);
            assert!(controller.denied.contains_key("private"));
            assert!(
                controller.jobs.is_empty(),
                "confirmed denial is not retried"
            );
            controller.directory_id += 1;
            install(&mut controller, "alpha", &["neighbor"]);
            controller.directory_id += 1;
            install(&mut controller, "alpha", &["private", "neighbor"]);
            assert!(
                controller
                    .workspace
                    .rooms
                    .iter()
                    .any(|room| room.id == "private")
            );
            assert!(
                controller.jobs.is_empty(),
                "fresh absence then reappearance follows normal discovery"
            );
        }
        fixture.await.unwrap();
    })
    .await
    .unwrap();
}
