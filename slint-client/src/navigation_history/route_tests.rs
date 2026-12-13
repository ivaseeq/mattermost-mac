use super::*;
use crate::{
    PostActions, PostLinks, PostRow, Postroom, RoomRow, Ui,
    controller::{
        Command,
        send_tests::{finish, request_with_headers},
        tests::{directory_fixture, history_post},
    },
    filter_rooms, render, rich_body,
};
use mm_client::LiveEvent;
use serde_json::{Value, json};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
    time::timeout,
};

async fn reply(mut stream: TcpStream, status: &str, content: Value) {
    let payload = content.to_string();
    stream.write_all(format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}", payload.len()).as_bytes()).await.unwrap();
}

async fn setup(room: &str, thread: bool) -> (Controller, TcpListener) {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}/", server.local_addr().unwrap());
    let (client, ()) = tokio::join!(Client::resume(&origin, "fixture"), async {
        let (mut conn, _) = server.accept().await.unwrap();
        let (headers, _) = request_with_headers(&mut conn).await;
        assert!(headers.starts_with("GET /api/v4/users/me "));
        reply(conn, "200 OK", json!({"id":"viewer","username":"viewer"})).await;
    });
    let mut ctrl = Controller {
        client: Some(client.unwrap()),
        ..Default::default()
    };
    let dir = directory_fixture("alpha", &["private", "neighbor"]);
    ctrl.workspace.teams = dir.teams;
    ctrl.workspace.selection.team = dir.selected;
    ctrl.workspace.install_rooms(dir.rooms);
    ctrl.workspace.select_room(Some(room.into()));
    ctrl.workspace.posts.push(history_post("root", 1, room));
    if thread {
        ctrl.workspace.select_thread(Some("root".into()));
        ctrl.root_post = Some(ctrl.workspace.posts[0].clone());
        let mut reply = history_post("private-reply", 2, room);
        reply.root_id = "root".into();
        ctrl.workspace.replies.push(reply);
    }
    ctrl.view_ready = Some(ctrl.workspace.selection.clone());
    (ctrl, server)
}

fn visit(ctrl: &mut Controller, thread: bool, anchor: Option<&str>) {
    ctrl.navigation.store(1, Ordering::Release);
    ctrl.command(Command::VisitHistory(
        ctrl.epoch,
        1,
        Address {
            team: "alpha".into(),
            room: "private".into(),
            thread: thread.then(|| "root".into()),
            context: None,
        },
        anchor.map(String::from),
    ));
}

fn posts() -> Value {
    json!({"order":["root"],"posts":{"root":{"id":"root","channel_id":"private","user_id":"viewer","create_at":1,"message":"stale body"}}})
}

fn directory(path: &str) -> Value {
    let channel =
        |id: &str| json!({"id":id, "name":id,"display_name":id,"type":"P","team_id":"alpha"});
    match path {
        "/api/v4/users/me/teams" => {
            json!([{"id":"alpha","name":"alpha","display_name":"Alpha"},{"id":"beta","name":"beta","display_name":"Beta"}])
        }
        "/api/v4/users/me/channels" => json!([channel("private"), channel("neighbor")]),
        "/api/v4/users/me/teams/alpha/channels/members" => json!([]),
        other => panic!("unexpected request {other}"),
    }
}

async fn hold_member(server: &TcpListener) -> TcpStream {
    loop {
        let (mut conn, _) = server.accept().await.unwrap();
        let (headers, _) = request_with_headers(&mut conn).await;
        let path = headers.split_whitespace().nth(1).unwrap();
        let response = match path {
            "/api/v4/posts/root/thread" => posts(),
            path if path.starts_with("/api/v4/channels/private/posts?") => posts(),
            "/api/v4/channels/private/members/viewer" => return conn,
            _ => directory(path),
        };
        reply(conn, "200 OK", response).await;
    }
}

#[tokio::test]
async fn history_final_membership_denial_removes_the_visible_thread_and_copy() {
    i_slint_backend_testing::init_no_event_loop();
    for (status, superseded) in [
        ("503 Unavailable", false),
        ("404 Not Found", false),
        ("403 Forbidden", false),
        ("404 Not Found", true),
        ("503 Unavailable", true),
    ] {
        timeout(Duration::from_secs(5), async {
            let (mut ctrl, server) = setup("private", true).await;
            let ui = Postroom::new().unwrap();
            let current = Ui::default();
            ui.on_filter_rooms(filter_rooms);
            ui.set_rooms(ModelRc::new(VecModel::<RoomRow>::default()));
            ui.set_posts(ModelRc::new(VecModel::<PostRow>::default()));
            ui.set_replies(ModelRc::new(VecModel::<PostRow>::default()));
            rich_body::wire(&ui);
            let show = |c: &Controller| {
                render(
                    &ui,
                    &current,
                    &c.navigation,
                    &c.visibility,
                    Arc::new(c.snapshot()),
                )
            };
            show(&ctrl);
            let old = ui.get_replies().row_data(0).unwrap();
            let copy = || {
                ui.global::<PostLinks>().invoke_copy_message_text(
                    old.id.clone(),
                    ui.global::<PostActions>().get_access_revision(),
                    old.formatted.clone(),
                )
            };
            assert!(copy());
            visit(&mut ctrl, false, None);
            let held = hold_member(&server).await;
            assert_eq!(ui.get_thread_root(), "root");
            reply(held, status, json!({})).await;
            // The HTTP task completed, but a notification obtained a new intent
            // before the controller saw the completed history request.
            let done = ctrl.jobs.join_next().await.unwrap().unwrap();
            if superseded {
                ctrl.navigation.store(2, Ordering::Release);
                ctrl.command(Command::OpenOriginal(ctrl.epoch, 2, "target".into(), false));
            }
            ctrl.complete(done);
            show(&ctrl);
            if superseded {
                assert_eq!(ctrl.navigation.load(Ordering::Acquire), 2);
                assert_eq!(ctrl.intent, 0);
                assert!(ctrl.open_job.is_some());
                assert!(ctrl.history_result.is_none());
            }
            if status.starts_with("503") {
                assert_eq!(ui.get_selected_room(), "private");
                assert!(copy());
                assert!(!ctrl.denied.contains_key("private"));
            } else {
                assert!(!copy(), "a fresh copy command after {status}");
                assert!(ctrl.denied.contains_key("private"));
                assert!(!ui.get_rooms().iter().any(|row| row.id == "private"));
                assert!(ui.get_rooms().iter().any(|row| row.id == "neighbor"));
                assert!(ui.get_thread_root().is_empty());
                assert_eq!(ui.get_replies().row_count(), 0);
                assert_eq!(ui.get_posts().row_count(), 0);
            }
            if superseded {
                let mut reads = 0;
                while ctrl.intent != 2 {
                    tokio::select! {
                        job = ctrl.jobs.join_next() => ctrl.complete(job.unwrap().unwrap()),
                        connection = server.accept() => {
                            let (mut conn, _) = connection.unwrap();
                            let (headers, _) = request_with_headers(&mut conn).await;
                            let path = headers.split_whitespace().nth(1).unwrap();
                            let body = match path {
                                "/api/v4/posts/target" => {
                                    reads += 1;
                                    json!({"id":"target","user_id":"viewer","channel_id":"neighbor","create_at":10,"message":format!("new target {reads}")})
                                }
                                "/api/v4/channels/neighbor" => json!({"id":"neighbor","name":"neighbor","display_name":"Neighbor","type":"P","team_id":"alpha"}),
                                "/api/v4/channels/neighbor/members/viewer" => json!({"channel_id":"neighbor","user_id":"viewer"}),
                                path if path.starts_with("/api/v4/channels/neighbor/posts?") => json!({"order":[],"posts":{}}),
                                path => directory(path),
                            };
                            reply(conn,"200 OK",body).await;
                        }
                    }
                }
                show(&ctrl);
                let denied = status.starts_with("404");
                assert_eq!(ctrl.active_context.as_deref(), Some("target"), "the new route must settle: {}",ctrl.error);
                assert_eq!(reads, if denied {2} else {1});
                assert_eq!(ctrl.workspace.posts[0].body, format!("new target {reads}"));
                assert_eq!(ui.get_selected_room(), "neighbor");
                assert_eq!(ui.get_rooms().iter().any(|r| r.id=="private"), !denied);
                assert!(!copy());
            }
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn history_waits_for_a_team_loss_after_an_early_rooms_error() {
    for removed in [true, false] {
        timeout(Duration::from_secs(5), async {
            let (mut ctrl, server) = setup("private", true).await;
            visit(&mut ctrl, false, None);
            let mut teams = None;
            let mut failed = false;
            while teams.is_none() || !failed {
                let (mut conn, _) = server.accept().await.unwrap();
                let (headers, _) = request_with_headers(&mut conn).await;
                let path = headers.split_whitespace().nth(1).unwrap();
                match path {
                    "/api/v4/users/me/teams" => teams = Some(conn),
                    "/api/v4/users/me/channels" => {
                        reply(conn, "403 Forbidden", json!({})).await;
                        failed = true;
                    }
                    _ => reply(conn, "200 OK", directory(path)).await,
                }
            }
            // Give the HTTP driver a chance to see the error first.
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            let available = if removed {
                json!([{"id":"beta","name":"beta","display_name":"Beta"}])
            } else {
                directory("/api/v4/users/me/teams")
            };
            reply(teams.unwrap(), "200 OK", available).await;
            finish(&mut ctrl).await;
            assert_eq!(
                ctrl.workspace.selection.team,
                if removed { "beta" } else { "alpha" }
            );
            assert_eq!(ctrl.workspace.selection.room.is_none(), removed);
            assert_eq!(ctrl.workspace.posts.is_empty(), removed);
            assert_eq!(ctrl.workspace.replies.is_empty(), removed);
            assert_eq!(ctrl.root_post.is_none(), removed);
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn history_posted_during_replay_needs_a_fresh_tail_and_visible_post_before_receipt() {
    use crate::controller::{READ_DWELL, VisibleRoom};
    timeout(Duration::from_secs(5), async {
        let (mut ctrl, server) = setup("neighbor", false).await;
        visit(&mut ctrl, false, None);
        let held = hold_member(&server).await;
        ctrl.live_event(Some(LiveEvent::ChannelChanged("private".into())));
        reply(held,"200 OK",json!({"channel_id":"private","user_id":"viewer"})).await;
        finish(&mut ctrl).await;
        assert_eq!(ctrl.workspace.selection.room.as_deref(),Some("private"));
        let sample = |c: &Controller, id: &str| {
            let now = Instant::now();
            *c.visibility.lock().unwrap() = Some(VisibleRoom {
                epoch: c.epoch,
                intent: c.intent,
                selection: c.workspace.selection.clone(),
                latest_post: id.into(),
                since: now - READ_DWELL,
                sampled: now,
            });
            now
        };
        let now = sample(&ctrl, "root");
        ctrl.maybe_mark_read(now);
        assert!(ctrl.receipt_job.is_none(), "old tail authorized an unbounded read");
        assert!(ctrl.view_dirty);
        ctrl.refresh_view();
        ctrl.maybe_mark_read(sample(&ctrl, "root"));
        assert!(ctrl.receipt_job.is_none());
        let (mut conn, _) = server.accept().await.unwrap();
        let (headers, _) = request_with_headers(&mut conn).await;
        assert!(headers.starts_with("GET /api/v4/channels/private/posts?"));
        let mut updated = posts();
        updated["order"] = json!(["new", "root"]);
        updated["posts"]["new"] = json!({"id":"new","channel_id":"private","user_id":"viewer","create_at":2,"message":"fresh"});
        reply(conn, "200 OK", updated).await;
        finish(&mut ctrl).await;
        assert_eq!(ctrl.workspace.posts.last().unwrap().id, "new");
        ctrl.maybe_mark_read(Instant::now());
        assert!(ctrl.receipt_job.is_none());
        ctrl.maybe_mark_read(sample(&ctrl, "new"));
        let (mut conn, _) = server.accept().await.unwrap();
        let (headers, body) = request_with_headers(&mut conn).await;
        assert!(headers.starts_with("POST /api/v4/channels/members/me/view "));
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["channel_id"],"private");
        reply(conn,"200 OK",json!({"status":"OK"})).await;
        finish(&mut ctrl).await;
    }).await.unwrap();
}

#[tokio::test]
async fn history_does_not_restore_a_thread_changed_before_the_last_membership_read() {
    for (room, stale) in [
        (Some("other"), false),
        (Some("private"), true),
        (None, true),
    ] {
        timeout(Duration::from_secs(5), async {
            let (mut ctrl, server) = setup("neighbor", false).await;
            visit(&mut ctrl, true, None);
            let held = hold_member(&server).await;
            ctrl.live_event(Some(LiveEvent::PostChanged(room.map(String::from))));
            reply(
                held,
                "200 OK",
                json!({"channel_id":"private","user_id":"viewer"}),
            )
            .await;
            finish(&mut ctrl).await;
            if stale {
                assert!(ctrl.root_post.is_none());
                assert_eq!(ctrl.workspace.selection.room.as_deref(), Some("neighbor"));
                assert!(ctrl.workspace.posts.iter().all(|p| p.body != "stale body"));
                assert!(ctrl.open_job.is_none());
                assert_eq!(ctrl.intent, 1);
                assert!(!ctrl.denied.contains_key("private"));
            } else {
                assert_eq!(ctrl.workspace.selection.root.as_deref(), Some("root"));
                assert_eq!(ctrl.root_post.as_ref().unwrap().id, "root");
            }
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn history_denial_preserves_a_final_queued_edit_locally_without_restoring_access() {
    use crate::{draft_io::DraftWriter, workspace::Draft};
    use local_state::LocalState;
    i_slint_backend_testing::init_no_event_loop();
    for reply_editor in [false, true] {
        timeout(Duration::from_secs(5), async {
            let (mut ctrl, server) = setup("private", true).await;
            let directory = tempfile::tempdir().unwrap();
            let origin = ctrl.client.as_ref().unwrap().server().to_owned();
            let open = || LocalState::open_at(directory.path(), &origin, "viewer").unwrap();
            ctrl.store = Some(open());
            ctrl.writer = Some(DraftWriter::start(open(), || {}).unwrap());
            ctrl.ensure_editors();
            let key = ctrl.workspace.selection.destination(reply_editor).unwrap();
            let other = ctrl.workspace.selection.destination(!reply_editor).unwrap();
            ctrl.edit(&other, Draft { text:"other editor".into(), edit:0 });
            ctrl.edit(&key, Draft { text:"previous".into(), edit:0 });
            assert!(ctrl.fence_drafts());
            let ui = Postroom::new().unwrap();
            let state = Ui::default();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            crate::wire_callbacks(&ui, &state, &tx, &ctrl.navigation, &ctrl.visibility);
            ui.set_rooms(ModelRc::new(VecModel::<RoomRow>::default()));
            ui.set_posts(ModelRc::new(VecModel::<PostRow>::default()));
            ui.set_replies(ModelRc::new(VecModel::<PostRow>::default()));
            let show = |c: &Controller| render(&ui, &state, &c.navigation, &c.visibility, Arc::new(c.snapshot()));
            show(&ctrl);
            visit(&mut ctrl, false, None);
            let held = hold_member(&server).await;
            ui.invoke_change_draft("last local text".into(), reply_editor);
            let queued = rx.try_recv().unwrap();
            assert!(matches!(&queued, Command::Edit(_, target, draft) if *target == key && draft.text=="last local text"));
            reply(held, "404 Not Found", json!({})).await;
            finish(&mut ctrl).await;
            show(&ctrl);
            assert!(!ui.get_rooms().iter().any(|row|row.id=="private"));
            ctrl.command(queued);
            // An old editor from another account and an acknowledged revision
            // cannot replace this local edit.
            ctrl.command(Command::Edit(ctrl.epoch+1,key.clone(),Draft{text:"other account".into(),edit:4}));
            ctrl.command(Command::Edit(ctrl.epoch,key.clone(),Draft{text:"old".into(),edit:0}));
            assert!(ctrl.fence_drafts());
            show(&ctrl);
            assert!(ctrl.denied.contains_key("private"));
            assert!(!ctrl.workspace.known_rooms.contains("private"));
            assert!(ui.get_thread_root().is_empty());
            assert!(!ui.get_rooms().iter().any(|row|row.id=="private"));
            let reopened = open();
            assert_eq!(reopened.try_draft("private",key.root.as_deref()).unwrap(), "last local text");
            assert_eq!(reopened.try_draft("private",other.root.as_deref()).unwrap(), "other editor");
            assert!(reopened.pending_sends().unwrap().is_empty());
        }).await.unwrap();
    }
}

#[tokio::test]
async fn history_ordinary_scroll_position_is_not_a_permanent_original_context() {
    let (mut ctrl, _server) = setup("neighbor", false).await;
    for original in [true, false] {
        let address = Address {
            team: "alpha".into(),
            room: "private".into(),
            thread: None,
            context: original.then(|| "position".into()),
        };
        let mut posts = vec![history_post("position", 1, "private")];
        for i in 1..super::super::HISTORY_PAGE {
            posts.push(history_post(&format!("post-{i}"), i as i64 + 1, "private"));
        }
        ctrl.install_history(
            1,
            address,
            Reading {
                directory: directory_fixture("alpha", &["private", "neighbor"]),
                posts,
                replies: Vec::new(),
                parent: None,
                anchor: Some("position".into()),
            },
        );
        assert_eq!(ctrl.can_load_history(), !original);
        assert_eq!(ctrl.snapshot().history_visible, !original);
        assert_eq!(ctrl.active_context.is_some(), original);
    }
}

#[tokio::test]
async fn history_retires_a_missing_team_without_waiting_for_rooms() {
    timeout(Duration::from_secs(5), async {
        let (mut ctrl, server) = setup("private", true).await;
        visit(&mut ctrl, false, None);
        let mut waiting = Vec::new();
        loop {
            let (mut conn, _) = server.accept().await.unwrap();
            let (headers, _) = request_with_headers(&mut conn).await;
            if headers.starts_with("GET /api/v4/users/me/teams ") {
                reply(
                    conn,
                    "200 OK",
                    json!([{"id":"beta","name":"beta","display_name":"Beta"}]),
                )
                .await;
                break;
            }
            waiting.push(conn);
        }
        finish(&mut ctrl).await;
        assert_eq!(ctrl.workspace.selection.team, "beta");
        assert!(ctrl.workspace.selection.room.is_none());
        assert!(ctrl.workspace.posts.is_empty() && ctrl.workspace.replies.is_empty());
        assert!(ctrl.root_post.is_none());
        assert!(ctrl.directory_job.is_some());
        drop(waiting);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn history_thread_not_found_does_not_revoke_its_channel() {
    timeout(Duration::from_secs(5), async {
        let (mut ctrl, server) = setup("private", false).await;
        visit(&mut ctrl, true, None);
        let mut sockets = Vec::new();
        // The thread can fail while the channel itself is still readable.
        loop {
            let (mut conn, _) = server.accept().await.unwrap();
            let (headers, _) = request_with_headers(&mut conn).await;
            let path = headers.split_whitespace().nth(1).unwrap();
            if path == "/api/v4/posts/root/thread" {
                reply(conn, "404 Not Found", json!({})).await;
                break;
            }
            if path.starts_with("/api/v4/channels/private/posts?") {
                sockets.push(conn);
                continue;
            }
            reply(conn, "200 OK", directory(path)).await;
        }
        finish(&mut ctrl).await;
        assert_eq!(ctrl.workspace.selection.room.as_deref(), Some("private"));
        assert_eq!(ctrl.workspace.posts.len(), 1);
        assert!(ctrl.denied.is_empty());
        assert!(ctrl.workspace.selection.root.is_none());
        drop(sockets);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn history_loads_the_contiguous_live_window_for_an_older_bookmark() {
    timeout(Duration::from_secs(5),async {
        let (mut ctrl, server)=setup("neighbor", false).await;
        visit(&mut ctrl,false,Some("p11"));
        let mut pages=Vec::new();
        let mut checks=0;
        loop {
            let (mut conn,_) = server.accept().await.unwrap();
            let (headers,_) = request_with_headers(&mut conn).await;
            let path = headers.split_whitespace().nth(1).unwrap();
            let response = match path {
                "/api/v4/channels/private/members/viewer" => {
                    checks+=1;
                    json!({"channel_id":"private","user_id":"viewer"})
                }
                path if path.starts_with("/api/v4/channels/private/posts?") => {
                    let limit = if path.contains("per_page=180") {180} else {
                        assert!(path.contains("per_page=60"));60
                    };
                    pages.push(limit);
                    let mut list=json!({"order":[],"posts":{}});
                    for n in ((121-limit.min(120))..=120).rev() {
                        let id=format!("p{n}");
                        list["order"].as_array_mut().unwrap().push(json!(id));
                        list["posts"][&id]=json!({"id":id,"channel_id":"private","user_id":"viewer","create_at":n,"message":id});
                    }
                    list
                }
                _=>directory(path),
            };
            reply(conn,"200 OK",response).await;
            if checks==2 {break;}
        }
        finish(&mut ctrl).await;
        assert_eq!(pages,[60,180]);
        assert!(ctrl.active_context.is_none());
        assert!(ctrl.can_load_history());
        assert_eq!(ctrl.history.requested,120);
        let posts=&ctrl.workspace.posts;
        assert_eq!(posts[10].id,"p11");
        assert_eq!(posts.last().unwrap().id,"p120");
        assert!(posts.windows(2).all(|w|w[0].created_at+1==w[1].created_at));
    }).await.unwrap();
}
