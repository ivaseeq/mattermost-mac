//! Exercise file search and gallery callbacks without accessing a system clipboard,
//! saved account, native window or external network.
use super::*;
use super::{
    send_tests::request_with_headers,
    tests::{directory_fixture, history_post},
};
use crate::{
    MediaPreview, PostActions, PostLinks, PostRow, Postroom, RoomRow, Ui, media, rich_body,
};
use i_slint_backend_testing::mock_elapsed_time;
use image::{Delay, Frame, Rgba, RgbaImage, codecs::gif::GifEncoder};
use serde_json::json;
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
    time::timeout,
};

async fn request(server: &TcpListener, path: &str) -> TcpStream {
    let (mut stream, _) = server.accept().await.unwrap();
    let (headers, _) = request_with_headers(&mut stream).await;
    assert_eq!(
        headers.lines().next().unwrap(),
        format!("GET /api/v4/{path} HTTP/1.1")
    );
    stream
}

async fn reply(mut stream: TcpStream, status: &str, body: &[u8]) {
    stream
        .write_all(
            format!(
                "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    stream.write_all(body).await.unwrap();
}

async fn answer(server: &TcpListener, path: &str, value: serde_json::Value) {
    reply(
        request(server, path).await,
        "200 OK",
        &serde_json::to_vec(&value).unwrap(),
    )
    .await;
}

fn two_frames() -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut encoder = GifEncoder::new(&mut bytes);
        for shade in [50, 200] {
            let image = RgbaImage::from_pixel(2, 2, Rgba([0, shade, 64, 255]));
            encoder
                .encode_frame(Frame::from_parts(
                    image,
                    0,
                    0,
                    Delay::from_numer_denom_ms(200, 1),
                ))
                .unwrap();
        }
    }
    bytes
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Case {
    FileReturnBefore,
    FileReturnAfter,
    OtherSession,
    MissingPost,
    MissingAtOpen,
    MissingAtPlay,
    ChangedWhilePlaying,
}

async fn deny_one_file_room(server: &TcpListener) -> TcpStream {
    let (mut batch, _) = server.accept().await.unwrap();
    let (headers, _) = request_with_headers(&mut batch).await;
    assert!(headers.starts_with("POST /api/v4/posts/ids "));
    reply(batch, "200 OK", &serde_json::to_vec(&json!([
        {"id":"original","channel_id":"private","file_ids":["mapA"],"user_id":"sender","message":"first","create_at":1},
        {"id":"other","channel_id":"neighbor","file_ids":["mapB"],"user_id":"sender","message":"second","create_at":1}
    ])).unwrap()).await;
    for _ in 0..2 {
        let (mut stream, _) = server.accept().await.unwrap();
        let (headers, _) = request_with_headers(&mut stream).await;
        let (id, post, channel) = match headers.lines().next().unwrap() {
            "GET /api/v4/files/mapA/info HTTP/1.1" => ("mapA", "original", "private"),
            "GET /api/v4/files/mapB/info HTTP/1.1" => ("mapB", "other", "neighbor"),
            line => panic!("unexpected request: {line}"),
        };
        reply(
            stream,
            "200 OK",
            &serde_json::to_vec(&json!({
                "id":id, "post_id":post, "channel_id":channel, "delete_at":0,
                "name":"map.gif","create_at":1
            }))
            .unwrap(),
        )
        .await;
    }
    answer(server,"users/me/channels", json!([
        {"id":"private","team_id":"alpha","type":"P","name":"private","display_name":"Private"},
        {"id":"neighbor","team_id":"alpha","type":"P","name":"neighbor","display_name":"Neighbor"}
    ])).await;
    let mut neighbor = None;
    for _ in 0..2 {
        let (mut stream, _) = server.accept().await.unwrap();
        let (headers, _) = request_with_headers(&mut stream).await;
        match headers.lines().next().unwrap() {
            "GET /api/v4/channels/private/members/viewer HTTP/1.1" => {
                reply(stream, "404 Not Found", b"{}").await;
            }
            "GET /api/v4/channels/neighbor/members/viewer HTTP/1.1" => neighbor = Some(stream),
            line => panic!("unexpected request: {line}"),
        }
    }
    neighbor.unwrap()
}

async fn scenario(case: Case) {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", server.local_addr().unwrap());
    let (client, ()) = tokio::join!(
        Client::resume(&url, "fixture"),
        answer(
            &server,
            "users/me",
            json!({"id":"viewer","username":"viewer"})
        )
    );
    let mut ctrl = Controller {
        client: Some(client.unwrap()),
        live_online: true,
        ..Default::default()
    };
    *ctrl.slot.lock().unwrap() = Some((ctrl.client.clone().unwrap(), ctrl.epoch));
    let dir = directory_fixture("alpha", &["private", "neighbor"]);
    ctrl.workspace.teams = dir.teams;
    ctrl.workspace.selection.team = dir.selected;
    ctrl.workspace.install_rooms(dir.rooms);
    ctrl.workspace.select_room(Some("private".into()));
    let mut source = history_post("original", 1, "private");
    source.files.push(FileInfo {
        id: "animation".into(),
        name: "trip.gif".into(),
        size: None,
        mime_type: Some("image/gif".into()),
    });
    ctrl.workspace.posts.push(source);
    ctrl.view_ready = Some(ctrl.workspace.selection.clone());

    let ui = Postroom::new().unwrap();
    ui.set_rooms(ModelRc::new(VecModel::<RoomRow>::default()));
    ui.set_posts(ModelRc::new(VecModel::<PostRow>::default()));
    ui.set_replies(ModelRc::new(VecModel::<PostRow>::default()));
    ui.on_filter_rooms(crate::filter_rooms);
    let state = Ui::default();
    let (tx, mut commands) = mpsc::unbounded_channel();
    rich_body::wire(&ui);
    media::wire_preview_with_dispatch(
        &ui,
        tokio::runtime::Handle::current(),
        state.clone(),
        ctrl.slot.clone(),
        ctrl.navigation.clone(),
        tx.clone(),
        |future| {
            tokio::task::spawn_local(future);
        },
    );
    let render = |c: &Controller| {
        crate::render(
            &ui,
            &state,
            &c.navigation,
            &c.visibility,
            Arc::new(c.snapshot()),
        )
    };
    render(&ctrl);
    ui.show().unwrap();
    mock_elapsed_time(Duration::from_millis(32));
    let preview = ui.global::<MediaPreview>();
    let post = ui.get_posts().row_data(0).unwrap();
    let copy = || {
        ui.global::<PostLinks>().invoke_copy_message_text(
            post.id.clone(),
            ui.global::<PostActions>().get_access_revision(),
            post.formatted.clone(),
        )
    };
    assert!(copy());
    if matches!(
        case,
        Case::FileReturnBefore | Case::FileReturnAfter | Case::OtherSession
    ) {
        let actions = crate::post_actions::wire_actions(
            &ui,
            tokio::runtime::Handle::current(),
            crate::action_client(&ui, ctrl.slot.clone(), tx),
            |_| panic!("return must not select a channel"),
            |_, _| {},
            |_, _| {},
        );
        let back = actions.parked_file_return(&ui);
        let panel = ui.global::<PostActions>();
        let neighbor = deny_one_file_room(&server).await;
        let denial = timeout(Duration::from_secs(2), commands.recv())
            .await
            .expect("Back must report a missing membership before the other room answers")
            .unwrap();
        let mut pending = Some(denial);
        if case == Case::OtherSession {
            ctrl.epoch += 1;
            *ctrl.slot.lock().unwrap() = Some((ctrl.client.clone().unwrap(), ctrl.epoch));
        }
        if case != Case::FileReturnAfter {
            ctrl.command(pending.take().unwrap());
            render(&ctrl);
            if case == Case::FileReturnBefore {
                assert!(!copy());
                assert_eq!(ui.get_posts().row_count(), 0);
            }
        }
        reply(
            neighbor,
            "200 OK",
            br#"{"channel_id":"neighbor","user_id":"viewer"}"#,
        )
        .await;
        back.await;
        if let Some(denial) = pending {
            ctrl.command(denial);
            render(&ctrl);
        }
        mock_elapsed_time(Duration::from_millis(32));
        if case == Case::OtherSession {
            assert!(!ctrl.denied.contains_key("private"));
            assert_eq!(panel.get_rows().row_count(), 0);
        } else {
            assert!(!copy());
            assert!(ctrl.denied.contains_key("private"));
            assert!(ui.get_rooms().iter().all(|room| room.id != "private"));
            assert!(ui.get_rooms().iter().any(|room| room.id == "neighbor"));
            assert!(panel.get_visible());
            assert_eq!(panel.get_rows().row_count(), 1);
            assert_eq!(panel.get_rows().row_data(0).unwrap().id, "mapB");
            assert_eq!(panel.get_return_focus_id(), "mapB");
        }
        ui.hide().unwrap();
        return;
    }
    let post_path = "posts/original";
    let member_path = "channels/private/members/viewer";
    let attachment =
        json!({"id":"original","channel_id":"private","file_ids":["animation"],"delete_at":0});
    let member = json!({"user_id":"viewer","channel_id":"private"});
    preview.invoke_open("animation".into());
    assert_eq!(preview.get_state(), "loading");
    if case == Case::MissingPost {
        reply(request(&server, post_path).await, "404 Not Found", b"{}").await;
    } else {
        answer(&server, post_path, attachment.clone()).await;
        if case != Case::MissingAtOpen {
            answer(&server, member_path, member.clone()).await;
            reply(
                request(&server, "files/animation").await,
                "200 OK",
                &two_frames(),
            )
            .await;
            answer(&server, post_path, attachment.clone()).await;
            answer(&server, member_path, member.clone()).await;
            while preview.get_state() == "loading" {
                tokio::task::yield_now().await;
            }
            assert!(preview.get_animated());
            assert!(!preview.get_playing());
            assert_eq!(preview.get_pixels().size().width, 2);
            preview.invoke_toggle_playback();
            answer(&server, post_path, attachment).await;
        }
        let held = request(&server, member_path).await;
        assert!(!preview.get_file().is_empty());
        assert!(commands.try_recv().is_err());
        if case == Case::ChangedWhilePlaying {
            reply(held, "200 OK", &serde_json::to_vec(&member).unwrap()).await;
            while !preview.get_playing() {
                tokio::task::yield_now().await;
            }
            ctrl.live_event(Some(LiveEvent::PostChanged(Some("neighbor".into()))));
            render(&ctrl);
            assert!(preview.get_playing());
            ctrl.live_event(Some(LiveEvent::PostChanged(Some("private".into()))));
            render(&ctrl);
            assert!(
                !preview.get_playing(),
                "invalidate playback before any new frame or history response"
            );
            mock_elapsed_time(Duration::from_millis(260));
        } else {
            reply(held, "404 Not Found", b"{}").await;
        }
    }
    while !preview.get_file().is_empty() {
        tokio::task::yield_now().await;
    }
    if matches!(case, Case::MissingAtOpen | Case::MissingAtPlay) {
        let denied = commands.try_recv().expect(
            "exact membership failure reaches the controller independently of gallery closure",
        );
        ctrl.command(denied);
        render(&ctrl);
        assert!(ctrl.denied.contains_key("private"));
        assert!(ui.get_rooms().iter().all(|r| r.id != "private"));
        assert!(ui.get_rooms().iter().any(|r| r.id == "neighbor"));
        assert_eq!(ui.get_posts().row_count(), 0);
        assert!(!copy());
    } else {
        assert!(commands.try_recv().is_err());
        assert!(!ctrl.denied.contains_key("private"));
        assert_eq!(ctrl.workspace.selection.room.as_deref(), Some("private"));
        if case == Case::MissingPost {
            assert!(copy());
        }
    }
    assert_eq!(preview.get_pixels().size().width, 0);
    assert!(preview.get_name().is_empty());
    assert!(!preview.get_playing());
    ui.hide().unwrap();
}

async fn run(case: Case) {
    i_slint_backend_testing::init_no_event_loop();
    let tasks = tokio::task::LocalSet::new();
    timeout(Duration::from_secs(6), tasks.run_until(scenario(case)))
        .await
        .unwrap();
}

#[tokio::test]
async fn file_return_revokes_before_an_unrelated_verification_finishes() {
    run(Case::FileReturnBefore).await;
}

#[tokio::test]
async fn file_return_keeps_the_authorized_hit_when_the_denial_renders_last() {
    run(Case::FileReturnAfter).await;
}

#[tokio::test]
async fn file_return_cannot_revoke_another_session() {
    run(Case::OtherSession).await;
}

#[tokio::test]
async fn a_global_result_denial_follows_the_room_into_its_own_team() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = Postroom::new().unwrap();
    ui.set_rooms(ModelRc::new(VecModel::<RoomRow>::default()));
    ui.set_posts(ModelRc::new(VecModel::<PostRow>::default()));
    ui.set_replies(ModelRc::new(VecModel::<PostRow>::default()));
    ui.on_filter_rooms(crate::filter_rooms);
    for rejoined in [false, true] {
        timeout(Duration::from_secs(5), async {
            let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/", server.local_addr().unwrap());
            let (client, ()) = tokio::join!(
                Client::resume(&url, "fixture"),
                answer(
                    &server,
                    "users/me",
                    json!({"id":"viewer","username":"viewer"})
                )
            );
            let mut ctrl = Controller {
                favorite_pending: true,
                live_online: true,
                ..Default::default()
            };
            ctrl.install_directory(directory_fixture("beta", &["other"]));
            ctrl.client = Some(client.unwrap());
            *ctrl.slot.lock().unwrap() = Some((ctrl.client.clone().unwrap(), ctrl.epoch));
            let state = Ui::default();
            let render = |ctrl: &Controller| {
                crate::render(
                    &ui,
                    &state,
                    &ctrl.navigation,
                    &ctrl.visibility,
                    Arc::new(ctrl.snapshot()),
                );
            };
            render(&ctrl);
            assert_eq!(ui.get_selected_team(), "beta");
            let (tx, mut commands) = mpsc::unbounded_channel();
            let (observed, _) = crate::action_client(&ui, ctrl.slot.clone(), tx)().unwrap();
            let path = "channels/private/members/viewer";
            let (error, ()) = tokio::join!(observed.require_membership("private"), async {
                reply(request(&server, path).await, "404 Not Found", b"{}").await;
            });
            assert_eq!(error.unwrap_err().status(), Some(404));
            ctrl.command(commands.recv().await.unwrap());
            assert!(ctrl.denied.contains_key("private"));
            assert!(ctrl.workspace.rooms.iter().any(|room| room.id == "other"));
            let pending = request(&server, path).await;
            if rejoined {
                reply(pending, "404 Not Found", b"{}").await;
                let denied = ctrl.jobs.join_next().await.unwrap().unwrap();
                ctrl.complete(denied);
                ctrl.live_event(Some(mm_client::LiveEvent::MembershipAdded {
                    room: "private".into(),
                    team: "alpha".into(),
                }));
                assert_eq!(
                    ctrl.jobs.len(),
                    1,
                    "a cross-team rejoin must start an exact probe"
                );
                answer(
                    &server,
                    path,
                    json!({"channel_id":"private","user_id":"viewer"}),
                )
                .await;
            } else {
                ctrl.install_directory(directory_fixture("alpha", &["neighbor", "private"]));
                render(&ctrl);
                assert!(ui.get_rooms().iter().all(|row| row.id != "private"));
                reply(
                    pending,
                    "200 OK",
                    br#"{"channel_id":"private","user_id":"viewer"}"#,
                )
                .await;
            }
            let proof = ctrl.jobs.join_next().await.unwrap().unwrap();
            ctrl.complete(proof);
            assert!(ctrl.denied.contains_key("private"));
            ctrl.install_directory(directory_fixture("alpha", &["neighbor", "private"]));
            render(&ctrl);
            assert!(ui.get_rooms().iter().any(|row| row.id == "neighbor"));
            assert!(
                ui.get_rooms().iter().any(|row| row.id == "private"),
                "a fresh alpha directory must release its verified private channel"
            );
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn missing_source_post_alone_does_not_revoke_the_channel() {
    run(Case::MissingPost).await;
}

#[tokio::test]
async fn opening_a_gif_retires_the_private_room_on_missing_membership() {
    run(Case::MissingAtOpen).await;
}

#[tokio::test]
async fn playing_a_gif_retires_the_private_room_on_missing_membership() {
    run(Case::MissingAtPlay).await;
}

#[tokio::test]
async fn live_post_change_stops_a_playing_gif_before_the_next_frame() {
    run(Case::ChangedWhilePlaying).await;
}
