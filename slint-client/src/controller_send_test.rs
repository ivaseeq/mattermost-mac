#[path = "controller/send_tests/account_switch.rs"]
mod account_switch;
#[path = "controller/send_tests/https_accounts.rs"]
mod https_accounts;
#[path = "controller/send_tests/owner_transfer.rs"]
mod owner_transfer;
#[path = "controller/send_tests/retained_visibility.rs"]
mod retained_visibility;

use super::*;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};

pub(super) const WAIT: Duration = Duration::from_secs(5);
pub(super) const ROOM: &str = "test-room";
pub(super) const USER: &str = "isolated-user";

pub(super) async fn request(stream: &mut TcpStream) -> (String, String) {
    let (headers, body) = request_with_headers(stream).await;
    (headers.lines().next().unwrap().to_owned(), body)
}

pub(super) async fn request_with_headers(stream: &mut TcpStream) -> (String, String) {
    read_fixture_request(stream, || false)
        .await
        .expect("fixture HTTP request")
        .expect("strict fixture requires an HTTP request")
}

async fn read_fixture_request(
    stream: &mut (impl tokio::io::AsyncRead + Unpin),
    may_close_empty: impl FnOnce() -> bool,
) -> std::io::Result<Option<(String, String)>> {
    let mut buffer = Vec::new();
    loop {
        let mut bytes = [0; 1024];
        let n = stream.read(&mut bytes).await?;
        if n == 0 {
            return if buffer.is_empty() && may_close_empty() {
                Ok(None)
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    format!("fixture HTTP EOF after {} bytes", buffer.len()),
                ))
            };
        }
        buffer.extend_from_slice(&bytes[..n]);
        let Some(end) = buffer.windows(4).position(|bytes| bytes == b"\r\n\r\n") else {
            continue;
        };
        let headers = std::str::from_utf8(&buffer[..end]).unwrap();
        let length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().unwrap())
            })
            .unwrap_or(0);
        if buffer.len() >= end + 4 + length {
            return Ok(Some((
                headers.to_owned(),
                String::from_utf8(buffer[end + 4..end + 4 + length].to_vec()).unwrap(),
            )));
        }
    }
}

#[tokio::test]
async fn quit_fixture_permits_only_empty_eof_during_drain() {
    async fn read(input: &[u8], draining: bool) -> std::io::Result<Option<(String, String)>> {
        let (mut client, mut server) = tokio::io::duplex(128);
        client.write_all(input).await.unwrap();
        client.shutdown().await.unwrap();
        read_fixture_request(&mut server, || draining).await
    }

    assert!(read(b"", true).await.unwrap().is_none());
    assert_eq!(
        read(b"", false).await.unwrap_err().kind(),
        std::io::ErrorKind::UnexpectedEof
    );
    for input in [
        b"GET /".as_slice(),
        b"GET / HTTP/1.1\r\nHost: loopback\r\n".as_slice(),
        b"POST / HTTP/1.1\r\nContent-Length: 2\r\n\r\na".as_slice(),
    ] {
        assert_eq!(
            read(input, true).await.unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
    }
    let (_, body) = read(b"POST / HTTP/1.1\r\nContent-Length: 2\r\n\r\nab", true)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(body, "ab");
}

pub(super) async fn json_reply(mut stream: TcpStream, body: Value) {
    let body = body.to_string();
    stream.write_all(format!(
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    ).as_bytes()).await.unwrap();
}

pub(super) async fn finish(controller: &mut Controller) {
    let job = timeout(WAIT, controller.jobs.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    controller.complete(job);
}

#[tokio::test]
async fn manual_add_preserves_the_active_accounts_writer_and_draft() {
    use crate::account_dispatch::{self, Event, ManualSignIn, Selection as AccountSelection};
    use crate::controller::{
        manual_auth::{ManualAuth, Outcome},
        runtime::ForegroundPorts,
        session_binding::Catalog,
    };
    use crate::draft_io::ExitMode;
    use account_switch::{A_NEWER, SAME_ROOM, SAME_USER, Server};
    use credentials::{FakeCatalog, SharedProfile};

    timeout(WAIT * 4, async {
        let a = Server::start("manual-add-a-token").await;
        let b = Server::start("manual-add-b-token").await;
        let (a_handle, b_handle) = (session_handle(1, 1), session_handle(2, 1));
        let saved = |server: &Server, login_session| SavedSession {
            server: server.origin.clone(),
            user_id: SAME_USER.into(),
            token: server.token.into(),
            login_session,
        };
        let profile = SharedProfile::new(vec![(a_handle.clone(), saved(&a, false))]);
        profile.allow_manual_login(b_handle.clone(), saved(&b, true));

        profile
            .scope(async {
                let (dispatch, mut events, task) =
                    account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                        ForegroundPorts::default()
                    });
                let wait_for_workspace =
                    async |events: &mut mpsc::UnboundedReceiver<Event>, server: &Server| {
                        let mut foreground = None;
                        loop {
                            match events.recv().await.unwrap() {
                                Event::Foreground(visit) => foreground = visit,
                                Event::Snapshot(activation, view) => {
                                    if let Some(visit) = &foreground
                                        && visit.activation == activation
                                        && view.selection.room.as_deref() == Some(SAME_ROOM)
                                        && !view.busy
                                    {
                                        assert_eq!(view.server, server.origin);
                                        break (visit.clone(), view);
                                    }
                                }
                                Event::Failed(error) => panic!("account switch failed: {error}"),
                                _ => {}
                            }
                        }
                    };
                assert!(
                    dispatch
                        .switch(AccountSelection {
                            target: a_handle.clone(),
                            expected: None,
                            revision: FakeCatalog.index().unwrap().active_revision,
                            foreground: None,
                        })
                        .is_some()
                );
                let (a1, view) = wait_for_workspace(&mut events, &a).await;
                assert_eq!(a1.handle, a_handle);
                assert!(dispatch.foreground(
                    &a1.activation,
                    Command::Edit(
                        view.epoch,
                        view.selection.destination(false).unwrap(),
                        Draft {
                            edit: view.draft.edit + 1,
                            text: A_NEWER.into()
                        },
                    ),
                ));

                let index = FakeCatalog.index().unwrap();
                assert!(
                    FakeCatalog
                        .remember_new_for_switch(
                            &saved(&b, true),
                            &a_handle,
                            index.active_revision + 1
                        )
                        .unwrap()
                        .is_none()
                );
                assert!(FakeCatalog.load(&b_handle).unwrap().is_none());
                let login = async |server: &Server| {
                    let mut auth = ManualAuth::default();
                    let (attempt, request) = auth.begin(
                        None,
                        server.origin.clone(),
                        "fixture".into(),
                        "synthetic-password".into(),
                    );
                    let scope = dispatch.exit_scope(Some(&a1.activation)).unwrap();
                    let mut intent = dispatch
                        .begin_manual_scoped(
                            scope,
                            attempt.clone(),
                            Some(&a1.activation),
                            Some(a_handle.clone()),
                            index.active_revision,
                        )
                        .unwrap();
                    assert!(matches!(
                        auth.complete(request.execute().await),
                        Some((_, Outcome::Verified))
                    ));
                    let client = auth.take_verified(&attempt).unwrap();
                    dispatch
                        .submit_manual(&mut intent, &attempt, client)
                        .unwrap()
                        .await
                        .unwrap()
                };

                let Err(error) = login(&a).await else {
                    panic!("an active account must reject a second sign-in");
                };
                assert_eq!(error, "A controller still owns this account’s drafts.");
                assert!(dispatch.is_foreground(&a1.activation));
                let unchanged = FakeCatalog.index().unwrap();
                assert_eq!(unchanged.profiles, [a_handle.clone()]);
                assert_eq!(unchanged.active, index.active);
                assert_eq!(unchanged.active_revision, index.active_revision);

                let Some(ManualSignIn::Remembered(confirmed)) = login(&b).await.unwrap() else {
                    panic!("a new verified account should be remembered and opened");
                };
                let (b1, view) = wait_for_workspace(&mut events, &b).await;
                assert_eq!(b1.activation, confirmed);
                assert_eq!(b1.handle, b_handle);
                assert_eq!(view.draft.text, "");
                assert!(dispatch.is_foreground(&b1.activation));
                assert!(!dispatch.is_foreground(&a1.activation));
                let selected = FakeCatalog.index().unwrap();
                assert_eq!(selected.profiles, [a_handle.clone(), b_handle.clone()]);
                assert_eq!(selected.active.as_ref(), Some(&b_handle));
                assert_eq!(selected.active_revision, index.active_revision + 1);
                assert!(dispatch.check_drafts().await);
                let stored_a = FakeCatalog
                    .open_local_state(&a_handle, &a.origin, SAME_USER)
                    .unwrap()
                    .unwrap();
                assert_eq!(stored_a.try_draft(SAME_ROOM, None).unwrap(), A_NEWER);

                assert!(
                    dispatch
                        .switch(AccountSelection {
                            target: a_handle.clone(),
                            expected: selected.active,
                            revision: selected.active_revision,
                            foreground: Some(b1.activation),
                        })
                        .is_some()
                );
                let (a2, view) = wait_for_workspace(&mut events, &a).await;
                assert_eq!(a2.activation.worker_id(), a1.activation.worker_id());
                assert_ne!(a2.activation, a1.activation);
                assert_eq!(view.draft.text, A_NEWER);
                let returned = FakeCatalog.index().unwrap();
                let mut duplicate = saved(&b, true);
                duplicate.token = "unused-duplicate-token".into();
                assert!(matches!(
                    FakeCatalog.remember_new_for_switch(
                        &duplicate, &a_handle, returned.active_revision
                    ),
                    Err(local_state::Error::SessionScopeConflict { remembered: Some(handle) })
                        if handle == b_handle
                ));
                let after_duplicate = FakeCatalog.index().unwrap();
                assert_eq!(after_duplicate.profiles, returned.profiles);
                assert_eq!(after_duplicate.active, returned.active);
                assert_eq!(after_duplicate.active_revision, returned.active_revision);
                assert_eq!(FakeCatalog.load(&b_handle).unwrap().unwrap().token, b.token);
                assert!(dispatch.is_foreground(&a2.activation));
                assert!(dispatch.stop(ExitMode::Save).await);
                assert!(task.await.unwrap().is_none());
                a.assert_posts(&[]);
                b.assert_posts(&[]);
            })
            .await;
        a.finish_and_assert_posts(&[]).await;
        b.finish_and_assert_posts(&[]).await;
    })
    .await
    .expect("manual Add fixture timed out");
}

#[tokio::test]
async fn live_read_state_rejects_an_already_completed_directory() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}/", server.local_addr().unwrap());
    let fixture = tokio::spawn(async move {
        let (mut stream, _) = server.accept().await.unwrap();
        assert!(
            request(&mut stream)
                .await
                .0
                .starts_with("GET /api/v4/users/me ")
        );
        json_reply(stream, json!({"id": USER, "username": "fixture"})).await;
    });
    let mut controller = Controller {
        client: Some(Client::resume(&address, "fixture-token").await.unwrap()),
        directory_id: 7,
        directory_dirty: false,
        ..Controller::default()
    };
    fixture.await.unwrap();

    let team = Team {
        id: "team".into(),
        name: "Team".into(),
    };
    let room = Room {
        id: ROOM.into(),
        name: "Test room".into(),
        detail: String::new(),
        last_post_at: 0,
        direct: false,
        unread: 0,
        mentions: 0,
        team_id: team.id.clone(),
    };
    controller.workspace.selection.team = team.id.clone();
    controller.workspace.install_rooms(vec![room.clone()]);
    controller
        .read_order
        .request_unread(ROOM.into(), "post".into());
    controller.read_order.next_unread(false).unwrap();
    let directory = |id, mentions| {
        let mut room = room.clone();
        room.unread = mentions;
        room.mentions = mentions;
        Job::Directory(
            0,
            id,
            Ok(Directory {
                teams: vec![team.clone()],
                selected: team.id.clone(),
                rooms: vec![room],
            }),
        )
    };
    controller.directory_job = Some(controller.jobs.spawn(pending::<Job>()));

    for _ in 0..32 {
        controller.live_event(Some(LiveEvent::ChannelChanged(ROOM.into())));
        controller.live_event(Some(LiveEvent::RoomsChanged));
    }
    assert!(controller.directory_job.is_some());
    assert_eq!(controller.directory_id, 7);

    let queued = directory(7, 1);
    controller.live_event(Some(LiveEvent::ChannelReadStateChanged));
    assert!(controller.directory_dirty);
    assert!(controller.directory_job.is_none());
    let fresh_id = controller.directory_id;
    assert_ne!(fresh_id, 7);

    // The worker can already have queued this result when the feed arrives.
    controller.directory_job = Some(controller.jobs.spawn(pending::<Job>()));
    controller.complete(queued);
    assert!(
        controller.directory_job.is_some(),
        "keep the replacement request"
    );
    assert_eq!(controller.workspace.rooms[0].mentions, 0);

    controller.complete(directory(fresh_id, 0));
    assert!(controller.directory_job.is_none());
    assert_eq!(controller.workspace.rooms[0].mentions, 0);
    assert!(controller.read_order.blocks_auto_read(ROOM));
}

#[tokio::test]
async fn reconnect_ignores_late_history_and_preserves_explicit_unread() {
    use super::tests::history_post;

    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = format!("http://{}/", server.local_addr().unwrap());
    let fixture = tokio::spawn(async move {
        let (mut conn, _) = server.accept().await.unwrap();
        assert!(
            request(&mut conn)
                .await
                .0
                .starts_with("GET /api/v4/users/me ")
        );
        json_reply(conn, json!({"id": USER, "username": "fixture"})).await;

        let (mut conn, _) = server.accept().await.unwrap();
        let (line, _) = request(&mut conn).await;
        assert!(line.starts_with(&format!(
            "POST /api/v4/users/{USER}/posts/cached/set_unread "
        )));
        json_reply(conn, json!({"status": "OK"})).await;

        let (mut conn, _) = server.accept().await.unwrap();
        let (line, body) = request(&mut conn).await;
        assert!(line.starts_with("POST /api/v4/channels/members/me/view "));
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["channel_id"],
            ROOM
        );
        json_reply(conn, json!({"status": "OK"})).await;
    });
    let mut controller = Controller {
        client: Some(Client::resume(&addr, "fixture-token").await.unwrap()),
        live_online: true,
        connected: true,
        ..Controller::default()
    };
    controller.workspace.select_room(Some(ROOM.into()));
    let selection = controller.workspace.selection.clone();
    controller.view_ready = Some(selection.clone());
    controller.workspace.posts = vec![history_post("cached", 1, ROOM)];
    let history = |generation, posts| Job::View {
        epoch: 0,
        intent: 0,
        generation,
        revision: 0,
        selection: selection.clone(),
        posts,
        replies: None,
    };
    let sample = |controller: &Controller, post: &str| {
        let now = Instant::now();
        *controller.visibility.lock().unwrap() = Some(VisibleRoom {
            epoch: 0,
            intent: 0,
            selection: selection.clone(),
            latest_post: post.into(),
            since: now - READ_DWELL,
            sampled: now,
        });
        now
    };

    let now = sample(&controller, "cached");
    controller.maybe_mark_read(now);
    assert!(controller.receipt_job.is_some());
    // The single-thread runtime hasn't polled the receipt task yet.
    let before = controller.view_generation.load(Ordering::Acquire);
    controller.live_event(Some(LiveEvent::Disconnected));
    let offline = controller.view_generation.load(Ordering::Acquire);
    controller.live_event(Some(LiveEvent::Disconnected));
    assert_eq!(controller.view_generation.load(Ordering::Acquire), offline);
    controller.complete(history(
        offline,
        Ok((vec![history_post("cached", 1, ROOM)], false)),
    ));
    assert_eq!(controller.view_ready.as_ref(), Some(&selection));
    controller.live_event(Some(LiveEvent::Connected));
    let reconnected = controller.view_generation.load(Ordering::Acquire);
    sample(&controller, "cached");
    finish(&mut controller).await;
    assert!(controller.mark_read.is_none());

    for generation in [before, offline] {
        controller.complete(history(
            generation,
            Ok((vec![history_post("late", 2, ROOM)], false)),
        ));
        assert!(controller.view_ready.is_none());
        assert_eq!(controller.workspace.posts[0].id, "cached");
    }
    controller.complete(history(
        reconnected,
        Err(Error::InvalidInput("fixture backfill failed")),
    ));
    let now = sample(&controller, "cached");
    controller.maybe_mark_read(now);
    assert!(controller.receipt_job.is_none());

    // The user's explicit mutation can run during backfill, and a successful
    // fetch must leave the explicit unread marker in force for this visit.
    controller.request_unread(ROOM.into(), "cached".into());
    finish(&mut controller).await;
    controller.complete(history(
        reconnected,
        Ok((vec![history_post("fresh", 3, ROOM)], false)),
    ));
    assert_eq!(controller.view_ready.as_ref(), Some(&selection));
    let now = sample(&controller, "fresh");
    controller.maybe_mark_read(now);
    assert!(controller.receipt_job.is_none());

    controller.read_order.observe_room(Some("another-room"));
    controller.maybe_mark_read(now);
    finish(&mut controller).await;
    timeout(WAIT, fixture).await.unwrap().unwrap();
}

#[tokio::test]
async fn delayed_channel_response_keeps_selected_timeline_editors_and_receipt() {
    use tokio::sync::oneshot;

    const NEW_ROOM: &str = "new-room";
    const OLD_POST: &str = "late-old-post";
    const ROOT: &str = "new-root";
    const REPLY: &str = "new-reply";

    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}/", server.local_addr().unwrap());
    let (old_requested, observed) = oneshot::channel();
    let (release, held) = oneshot::channel();
    let fixture = tokio::spawn(async move {
        let post = |id, room, root, time| {
            json!({"id": id, "channel_id": room, "root_id": root,
                   "user_id": USER, "message": id, "create_at": time})
        };
        let (mut conn, _) = server.accept().await.unwrap();
        assert!(
            request(&mut conn)
                .await
                .0
                .starts_with("GET /api/v4/users/me ")
        );
        json_reply(conn, json!({"id": USER, "username": "fixture"})).await;

        let (mut old_conn, _) = server.accept().await.unwrap();
        assert!(
            request(&mut old_conn)
                .await
                .0
                .starts_with("GET /api/v4/channels/test-room/posts?")
        );
        old_requested.send(()).unwrap();

        for _ in 0..3 {
            let (mut conn, _) = server.accept().await.unwrap();
            let (line, _) = request(&mut conn).await;
            let root = post(ROOT, NEW_ROOM, "", 1);
            let reply = if line.starts_with("GET /api/v4/channels/new-room/posts?") {
                json!({"order": [ROOT], "posts": {(ROOT): root}})
            } else {
                assert!(line.starts_with("GET /api/v4/posts/new-root/thread "));
                json!({"order": [ROOT, REPLY], "posts": {
                    (ROOT): root, (REPLY): post(REPLY, NEW_ROOM, ROOT, 2)
                }})
            };
            json_reply(conn, reply).await;
        }
        held.await.unwrap();
        json_reply(
            old_conn,
            json!({"order": [OLD_POST], "posts": {
                (OLD_POST): post(OLD_POST, ROOM, "", 3)
            }}),
        )
        .await;

        let (mut conn, _) = server.accept().await.unwrap();
        let (line, body) = request(&mut conn).await;
        assert!(line.starts_with("POST /api/v4/channels/members/me/view "));
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["channel_id"],
            NEW_ROOM
        );
        json_reply(conn, json!({"status": "OK"})).await;
    });

    let mut controller = Controller {
        client: Some(Client::resume(&address, "fixture-token").await.unwrap()),
        ..Controller::default()
    };
    controller.workspace.install_rooms(
        [ROOM, NEW_ROOM]
            .into_iter()
            .map(|id| Room {
                id: id.into(),
                name: id.into(),
                team_id: "team".into(),
                detail: String::new(),
                last_post_at: 0,
                direct: false,
                unread: 1,
                mentions: 0,
            })
            .collect(),
    );
    controller.workspace.select_room(None);
    controller.navigation.store(1, Ordering::Release);
    controller.command(Command::SelectRoom(0, 1, String::new(), ROOM.into()));
    timeout(WAIT, observed).await.unwrap().unwrap();
    // Keep the completed-response lane testable independently of request
    // cancellation. The real refresh keeps its original routing metadata.
    let _old_request = controller.view_job.take().unwrap();
    let old_destination = controller.workspace.selection.destination(false).unwrap();
    let old_draft = Draft {
        text: "old channel draft".into(),
        edit: 1,
    };
    controller
        .workspace
        .drafts
        .edit(&old_destination, old_draft.clone());

    controller.navigation.store(2, Ordering::Release);
    controller.command(Command::SelectRoom(0, 2, String::new(), NEW_ROOM.into()));
    finish(&mut controller).await;
    controller.navigation.store(3, Ordering::Release);
    controller.command(Command::OpenThread(0, 3, NEW_ROOM.into(), ROOT.into()));
    finish(&mut controller).await;

    let selection = controller.workspace.selection.clone();
    assert_eq!(selection.room.as_deref(), Some(NEW_ROOM));
    assert_eq!(selection.root.as_deref(), Some(ROOT));
    let channel_draft = Draft {
        text: "new channel draft".into(),
        edit: 2,
    };
    let thread_draft = Draft {
        text: "new thread draft".into(),
        edit: 3,
    };
    controller.workspace.drafts.edit(
        &selection.destination(false).unwrap(),
        channel_draft.clone(),
    );
    controller
        .workspace
        .drafts
        .edit(&selection.destination(true).unwrap(), thread_draft.clone());
    let before = controller.snapshot();
    assert_eq!(before.draft, channel_draft);
    assert_eq!(before.reply_draft, thread_draft);
    assert_eq!(
        before
            .posts
            .iter()
            .map(|row| row.id.as_str())
            .collect::<Vec<_>>(),
        [ROOT]
    );
    assert_eq!(
        before
            .replies
            .iter()
            .map(|row| row.id.as_str())
            .collect::<Vec<_>>(),
        [REPLY]
    );

    release.send(()).unwrap();
    let late = timeout(WAIT, controller.jobs.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        matches!(&late, Job::View { selection, posts: Ok((posts, _)), .. }
        if selection.room.as_deref() == Some(ROOM) && posts.len() == 1 && posts[0].id == OLD_POST)
    );
    controller.complete(late);

    let after = controller.snapshot();
    assert_eq!(after.selection, selection);
    assert_eq!(after.posts, before.posts);
    assert_eq!(after.replies, before.replies);
    assert_eq!(after.draft, channel_draft);
    assert_eq!(after.reply_draft, thread_draft);
    assert_eq!(
        controller.workspace.drafts.entries.get(&old_destination),
        Some(&old_draft)
    );
    assert!(controller.mark_read.is_none());
    assert!(controller.receipt_job.is_none());

    let now = Instant::now();
    *controller.visibility.lock().unwrap() = Some(VisibleRoom {
        epoch: 0,
        intent: 3,
        selection,
        latest_post: ROOT.into(),
        since: now - READ_DWELL,
        sampled: now,
    });
    controller.maybe_mark_read(now);
    finish(&mut controller).await;
    assert_eq!(controller.mark_read, Some((NEW_ROOM.into(), ROOT.into())));
    timeout(WAIT, fixture).await.unwrap().unwrap();
}

#[tokio::test]
async fn delayed_history_from_an_old_account_cannot_replace_the_current_account() {
    use tokio::sync::oneshot;

    const NEXT_USER: &str = "other-isolated-user";
    const ROOT: &str = "shared-root";
    const OLD_POST: &str = "old-account-post";
    const OLD_REPLY: &str = "old-account-reply";
    const NEXT_POST: &str = "current-account-post";
    const NEXT_REPLY: &str = "current-account-reply";

    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}/", server.local_addr().unwrap());
    let (old_requested, observed) = oneshot::channel();
    let (release, held) = oneshot::channel();
    let fixture = tokio::spawn(async move {
        let page = |user: &str, post: &str, reply: &str, thread: bool| {
            let row = |id, root, time| {
                json!({"id": id, "channel_id": ROOM, "root_id": root,
                       "user_id": user, "message": id, "create_at": time})
            };
            let (id, root) = if thread { (reply, ROOT) } else { (post, "") };
            json!({"order": [ROOT, id], "posts": {(ROOT): row(ROOT, "", 1), (id): row(id, root, 2)}})
        };
        let mut held_connections = Vec::new();
        let mut old_requested = Some(old_requested);
        for (user, token, username) in [
            (USER, "old-token", "previous"),
            (NEXT_USER, "new-token", "current"),
        ] {
            let (mut conn, _) = server.accept().await.unwrap();
            let (headers, _) = request_with_headers(&mut conn).await;
            assert!(headers.starts_with("GET /api/v4/users/me "));
            assert!(
                headers
                    .to_ascii_lowercase()
                    .contains(&format!("authorization: bearer {token}"))
            );
            json_reply(conn, json!({"id": user, "username": username})).await;

            let mut paths = Vec::new();
            for _ in 0..2 {
                let (mut conn, _) = server.accept().await.unwrap();
                let (headers, _) = request_with_headers(&mut conn).await;
                assert!(
                    headers
                        .to_ascii_lowercase()
                        .contains(&format!("authorization: bearer {token}"))
                );
                let thread = headers.starts_with("GET /api/v4/posts/shared-root/thread ");
                assert!(thread || headers.starts_with("GET /api/v4/channels/test-room/posts?"));
                paths.push(thread);
                if user == USER {
                    held_connections.push((conn, thread));
                } else {
                    json_reply(conn, page(user, NEXT_POST, NEXT_REPLY, thread)).await;
                }
            }
            assert_ne!(paths[0], paths[1]);
            if user == USER {
                old_requested.take().unwrap().send(()).unwrap();
            }
        }
        held.await.unwrap();
        for (conn, thread) in held_connections {
            json_reply(conn, page(USER, OLD_POST, OLD_REPLY, thread)).await;
        }

        let (mut conn, _) = server.accept().await.unwrap();
        let (headers, body) = request_with_headers(&mut conn).await;
        assert!(headers.starts_with("POST /api/v4/channels/members/me/view "));
        assert!(
            headers
                .to_ascii_lowercase()
                .contains("authorization: bearer new-token")
        );
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["channel_id"],
            ROOM
        );
        json_reply(conn, json!({"status": "OK"})).await;
    });

    let profile = tempfile::tempdir().unwrap();
    let open = |user| LocalState::open_at(profile.path(), &address, user).unwrap();
    let seed = |user, channel, thread| {
        let mut store = open(user);
        store.set_draft(ROOM, None, channel).unwrap();
        store.set_draft(ROOM, Some(ROOT), thread).unwrap();
        store
    };
    let mut controller = Controller {
        client: Some(Client::resume(&address, "old-token").await.unwrap()),
        store: Some(seed(
            USER,
            "previous channel draft",
            "previous thread draft",
        )),
        ..Controller::default()
    };
    let select = |controller: &mut Controller| {
        // Both accounts open the same route on the same server. Route identity
        // alone cannot distinguish the old and current sessions.
        controller.workspace.select_room(Some(ROOM.into()));
        controller.workspace.select_thread(Some(ROOT.into()));
        controller.ensure_editors();
        controller.refresh_view();
    };
    assert_eq!(controller.client.as_ref().unwrap().me().id, USER);
    select(&mut controller);
    let previous = controller.snapshot();
    assert_eq!(previous.draft.text, "previous channel draft");
    assert_eq!(previous.reply_draft.text, "previous thread draft");
    timeout(WAIT, observed).await.unwrap().unwrap();

    // Exercise completion across reset even if cancellation cannot stop an
    // old response. The completed job retains the original request metadata.
    let mut retired = std::mem::take(&mut controller.jobs);
    controller.reset();
    let epoch = controller.epoch;
    controller.client = Some(Client::resume(&address, "new-token").await.unwrap());
    assert_eq!(controller.client.as_ref().unwrap().me().id, NEXT_USER);
    controller.store = Some(seed(
        NEXT_USER,
        "current channel draft",
        "current thread draft",
    ));
    select(&mut controller);
    finish(&mut controller).await;
    let before = controller.snapshot();
    assert_eq!(before.account, "current");
    assert_eq!(before.selection, previous.selection);
    assert_eq!(
        before
            .posts
            .iter()
            .map(|post| post.id.as_str())
            .collect::<Vec<_>>(),
        [ROOT, NEXT_POST]
    );
    assert_eq!(
        before
            .replies
            .iter()
            .map(|post| post.id.as_str())
            .collect::<Vec<_>>(),
        [NEXT_REPLY]
    );
    assert_eq!(before.draft.text, "current channel draft");
    assert_eq!(before.reply_draft.text, "current thread draft");

    release.send(()).unwrap();
    let late = timeout(WAIT, retired.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        matches!(&late, Job::View { epoch: old_epoch, selection, posts: Ok((posts, _)), replies: Some(Ok(replies)), .. }
        if *old_epoch != epoch && selection == &before.selection
            && posts.iter().any(|post| post.id == OLD_POST)
            && replies.iter().any(|post| post.id == OLD_REPLY))
    );
    controller.complete(late);
    let after = controller.snapshot();
    assert_eq!(after.account, before.account);
    assert_eq!(after.selection, before.selection);
    assert_eq!(after.posts, before.posts);
    assert_eq!(after.replies, before.replies);
    assert_eq!(after.draft, before.draft);
    assert_eq!(after.reply_draft, before.reply_draft);
    assert!(controller.mark_read.is_none() && controller.receipt_job.is_none());

    let now = Instant::now();
    *controller.visibility.lock().unwrap() = Some(VisibleRoom {
        epoch,
        intent: controller.intent,
        selection: after.selection,
        latest_post: NEXT_POST.into(),
        since: now - READ_DWELL,
        sampled: now,
    });
    controller.maybe_mark_read(now);
    finish(&mut controller).await;
    assert_eq!(controller.mark_read, Some((ROOM.into(), NEXT_POST.into())));
    timeout(WAIT, fixture).await.unwrap().unwrap();
    assert_eq!(
        open(USER).try_draft(ROOM, None).unwrap(),
        "previous channel draft"
    );
    assert_eq!(
        open(USER).try_draft(ROOM, Some(ROOT)).unwrap(),
        "previous thread draft"
    );
    assert_eq!(
        open(NEXT_USER).try_draft(ROOM, None).unwrap(),
        "current channel draft"
    );
    assert_eq!(
        open(NEXT_USER).try_draft(ROOM, Some(ROOT)).unwrap(),
        "current thread draft"
    );
}

#[tokio::test]
async fn accepted_reply_with_lost_response_survives_restart_without_duplicate_or_draft_loss() {
    timeout(WAIT * 2, async {
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = format!("http://{}/", server.local_addr().unwrap());
        let fixture = tokio::spawn(async move {
            let (mut conn, _) = server.accept().await.unwrap();
            assert!(
                request(&mut conn)
                    .await
                    .0
                    .starts_with("GET /api/v4/users/me ")
            );
            json_reply(conn, json!({"id": USER, "username":"fixture"})).await;

            let (mut conn, _) = server.accept().await.unwrap();
            let (line, body) = request(&mut conn).await;
            assert!(line.starts_with("POST /api/v4/posts "));
            let payload: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(payload["channel_id"], ROOM);
            assert_eq!(payload["root_id"], "thread-root");
            assert_eq!(payload["message"], "accepted once");
            assert_eq!(
                payload["props"]["postroom_pending_id"],
                payload["pending_post_id"]
            );
            let saved = json!({
                "id": "accepted-reply", "channel_id": ROOM, "root_id": "thread-root",
                "user_id": USER, "message": payload["message"], "create_at": 9,
                "props": payload["props"]
            });
            // Commit to fixture state but drop the connection before sending any response bytes.
            drop(conn);

            let (mut conn, _) = server.accept().await.unwrap();
            assert!(
                request(&mut conn)
                    .await
                    .0
                    .starts_with("GET /api/v4/users/me ")
            );
            json_reply(conn, json!({"id": USER, "username":"fixture"})).await;

            for show_receipt in [false, true] {
                let (mut conn, _) = server.accept().await.unwrap();
                let (line, _) = request(&mut conn).await;
                assert!(line.starts_with("GET /api/v4/channels/test-room/posts?per_page=60 "));
                let body = if show_receipt {
                    json!({"order":["accepted-reply"],"posts":{"accepted-reply":saved}})
                } else {
                    json!({"order":[],"posts":{}})
                };
                json_reply(conn, body).await;
            }
            assert!(
                timeout(Duration::from_millis(150), server.accept())
                    .await
                    .is_err()
            );
        });

        let temp = tempfile::tempdir().unwrap();
        let key = Destination {
            room: ROOM.into(),
            root: Some("thread-root".into()),
        };
        let open = || LocalState::open_at(temp.path(), &addr, USER).unwrap();
        let make = |client| {
            let mut controller = Controller {
                client: Some(client),
                store: Some(open()),
                writer: Some(DraftWriter::start(open(), || {}).unwrap()),
                ..Controller::default()
            };
            controller.workspace.known_rooms.insert(key.room.clone());
            controller.workspace.selection.room(Some(key.room.clone()));
            controller.workspace.selection.thread(key.root.clone());
            controller
        };
        let mut before = make(Client::resume(&addr, "synthetic-token").await.unwrap());
        before.send(
            key.clone(),
            Draft {
                text: "accepted once".into(),
                edit: 1,
            },
            Vec::new(),
        );
        finish(&mut before).await;
        assert!(!before.snapshot().thread_delivery.attempt.is_empty());
        let newer = Draft {
            text: "new unsent edit".into(),
            edit: 2,
        };
        before.edit(&key, newer.clone());
        assert!(before.fence_drafts());
        let pending = open().pending_sends().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].body, "accepted once");
        assert_eq!(open().draft(ROOM, key.root.as_deref()), newer.text);
        drop(before);

        let mut after = make(Client::resume(&addr, "synthetic-token").await.unwrap());
        after.restore_attempts();
        after.ensure_draft(&key);
        after.command(Command::Discard(
            after.epoch,
            key.clone(),
            "stale-attempt".into(),
        ));
        after.command(Command::CheckDelivery(
            after.epoch,
            key.clone(),
            "stale-attempt".into(),
        ));
        assert!(after.jobs.is_empty());
        assert_eq!(open().pending_sends().unwrap(), pending);
        assert!(!after.snapshot().thread_delivery.attempt.is_empty());
        after.command(Command::CheckDelivery(
            after.epoch,
            key.clone(),
            pending[0].pending_id.clone(),
        ));
        finish(&mut after).await;
        assert!(
            !after.snapshot().thread_delivery.attempt.is_empty(),
            "missing receipt is not proof of failure"
        );
        assert_eq!(open().pending_sends().unwrap(), pending);
        after.command(Command::CheckDelivery(
            after.epoch,
            key.clone(),
            pending[0].pending_id.clone(),
        ));
        finish(&mut after).await;
        assert!(after.snapshot().thread_delivery.attempt.is_empty());
        assert!(open().pending_sends().unwrap().is_empty());
        assert_eq!(open().draft(ROOM, key.root.as_deref()), newer.text);
        assert_eq!(after.workspace.drafts.entries[&key].text, newer.text);
        // An old check action dispatched after confirmation has no send fallback.
        after.command(Command::CheckDelivery(
            after.epoch,
            key,
            pending[0].pending_id.clone(),
        ));
        assert!(after.jobs.is_empty());
        fixture.await.unwrap();
    })
    .await
    .unwrap();
}

pub(super) async fn sending_controller(addr: &str, open: impl Fn() -> LocalState) -> Controller {
    let mut controller = Controller {
        client: Some(
            timeout(WAIT, Client::resume(addr, "synthetic-token"))
                .await
                .unwrap()
                .unwrap(),
        ),
        store: Some(open()),
        writer: Some(DraftWriter::start(open(), || {}).unwrap()),
        ..Controller::default()
    };
    controller.workspace.known_rooms.insert(ROOM.into());
    controller.workspace.selection.room(Some(ROOM.into()));
    controller
}

#[tokio::test]
async fn emoji_history_records_only_current_confirmed_delivery_and_accessible_reactions() {
    let (_server, client) = logout_fixture(false).await;
    let base = tempfile::tempdir().unwrap();
    let server = client.server().to_owned();
    let open = || LocalState::open_at(base.path(), &server, USER).unwrap();
    let mut store = open();
    let key = Destination {
        room: ROOM.into(),
        root: None,
    };
    let original = PendingSend {
        pending_id: "pending".into(),
        channel_id: ROOM.into(),
        root_id: None,
        body: "private fixture 🚀".into(),
        file_ids: vec![],
    };
    store.record_send(&original).unwrap();
    let mut controller = Controller {
        client: Some(client),
        store: Some(store),
        writer: Some(DraftWriter::start(open(), || {}).unwrap()),
        epoch: 7,
        ..Controller::default()
    };
    controller.workspace.selection.room(Some(ROOM.into()));
    controller.workspace.known_rooms.insert(ROOM.into());
    controller.workspace.drafts.attempts.insert(
        key.clone(),
        Attempt {
            id: original.pending_id.clone(),
            draft: Draft {
                text: original.body,
                edit: 1,
            },
            checking: true,
        },
    );
    controller.edit(
        &key,
        Draft {
            text: "new unsent draft 👀".into(),
            edit: 2,
        },
    );
    controller.complete(Job::Delivery(
        7,
        key.clone(),
        "pending".into(),
        Err(Error::Transport),
        false,
    ));
    let mut post = super::tests::history_post("confirmed", 1, ROOM);
    post.user_id = USER.into();
    post.pending_id = "pending".into();
    controller.complete(Job::Delivery(
        6,
        key.clone(),
        "pending".into(),
        Ok(Some(post.clone())),
        true,
    ));
    assert!(open().recent_emoji().unwrap().is_empty());

    controller.complete(Job::Delivery(
        7,
        key.clone(),
        "pending".into(),
        Ok(Some(post.clone())),
        true,
    ));
    assert_eq!(controller.snapshot().recent_emoji, ["🚀"]);
    assert_eq!(controller.snapshot().draft.text, "new unsent draft 👀");

    controller.workspace.posts.push(post);
    let writer = controller.writer.as_ref().unwrap();
    assert!(writer.fence());
    let paused = writer.pause();
    controller.command(Command::ReactionEmojiUsed(6, "confirmed".into(), "👀"));
    controller.command(Command::ReactionEmojiUsed(7, "confirmed".into(), "🎉"));
    assert_eq!(controller.snapshot().recent_emoji, ["🎉", "🚀"]);
    assert_eq!(
        open().recent_emoji().unwrap(),
        ["🚀"],
        "reaction history should wait for the background writer"
    );
    drop(paused);
    assert!(controller.writer.as_ref().unwrap().fence());
    assert_eq!(open().recent_emoji().unwrap(), ["🎉", "🚀"]);
    Arc::make_mut(&mut controller.denied).insert(ROOM.into(), "revoked".into());
    controller.command(Command::ReactionEmojiUsed(7, "confirmed".into(), "✅"));
    assert_eq!(controller.snapshot().recent_emoji, ["🎉", "🚀"]);
    controller.reset();
    assert!(controller.snapshot().recent_emoji.is_empty());
}

#[tokio::test]
async fn emoji_history_omits_a_late_post_ack_after_team_loss_but_clears_the_outbox() {
    let (server, client) = logout_fixture(false).await;
    let base = tempfile::tempdir().unwrap();
    let origin = client.server().to_owned();
    let open = || LocalState::open_at(base.path(), &origin, USER).unwrap();
    let mut controller = Controller::default();
    controller.install_directory(tests::directory_fixture("alpha", &[ROOM]));
    controller.client = Some(client);
    controller.store = Some(open());
    controller.writer = Some(DraftWriter::start(open(), || {}).unwrap());
    controller.remember_emoji(&["🎉"]);

    let key = controller.workspace.selection.destination(false).unwrap();
    controller.command(Command::Send(
        controller.epoch,
        key.clone(),
        Draft {
            text: "message in the old team 🚀".into(),
            edit: 1,
        },
        Vec::new(),
    ));
    let (mut held_ack, _) = timeout(WAIT, server.accept()).await.unwrap().unwrap();
    let (line, body) = request(&mut held_ack).await;
    assert!(line.starts_with("POST /chat/api/v4/posts "));
    let payload: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(payload["channel_id"], ROOM);
    assert_eq!(payload["message"], "message in the old team 🚀");
    assert!(open().pending_send(ROOM, None).unwrap().is_some());

    controller.refresh_directory();
    get_draft_fixture(
        &server,
        "/chat/api/v4/users/me/teams",
        json!([{"id":"beta","display_name":"Second","name":"beta"}]),
    )
    .await;
    finish(&mut controller).await;
    assert!(!controller.workspace.known_rooms.contains(ROOM));
    assert!(
        !controller.denied.contains_key(ROOM),
        "team loss is not a room denial"
    );

    for _ in 0..2 {
        let (mut conn, _) = timeout(WAIT, server.accept()).await.unwrap().unwrap();
        let (line, _) = request(&mut conn).await;
        let body = match line.split_whitespace().nth(1).unwrap() {
            "/chat/api/v4/users/me/channels" => {
                json!([{"id":"allowed","team_id":"beta","type":"O","name":"current","display_name":"Current"}])
            }
            "/chat/api/v4/users/me/teams/beta/channels/members" => json!([]),
            _ => panic!("unexpected request while loading the remaining team: {line}"),
        };
        json_reply(conn, body).await;
    }
    finish(&mut controller).await;
    assert_eq!(controller.workspace.selection.team, "beta");
    assert_eq!(
        controller.workspace.selection.room.as_deref(),
        Some("allowed")
    );

    json_reply(
        held_ack,
        json!({
            "id":"sent-in-old-room", "channel_id":ROOM, "user_id":USER,
            "message":payload["message"], "create_at":9, "props":payload["props"]
        }),
    )
    .await;
    finish(&mut controller).await;
    assert!(controller.writer.as_ref().unwrap().fence());
    assert!(!controller.workspace.drafts.attempts.contains_key(&key));
    assert!(open().pending_send(ROOM, None).unwrap().is_none());
    assert!(open().try_draft(ROOM, None).unwrap().is_empty());
    assert_eq!(controller.snapshot().recent_emoji, ["🎉"]);
    assert_eq!(open().recent_emoji().unwrap(), ["🎉"]);
}

#[tokio::test]
async fn queued_submit_cannot_resend_an_acknowledged_draft_or_send_a_new_edit() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = format!("http://{}/", server.local_addr().unwrap());
    let fixture = tokio::spawn(async move {
        get_draft_fixture(
            &server,
            "/api/v4/users/me",
            json!({"id": USER, "username":"fixture"}),
        )
        .await;
        for id in ["original", "intentional-repeat"] {
            let (mut conn, _) = server.accept().await.unwrap();
            let (line, body) = request(&mut conn).await;
            assert!(line.starts_with("POST /api/v4/posts "));
            let payload: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(payload["message"], "same text");
            assert_eq!(payload["channel_id"], ROOM);
            assert_eq!(payload["root_id"], "");
            json_reply(
                conn,
                json!({
                    "id":id, "channel_id":ROOM, "user_id":USER, "message":payload["message"],
                    "create_at":9, "props":payload["props"]
                }),
            )
            .await;
        }
    });
    let temp = tempfile::tempdir().unwrap();
    let open = || LocalState::open_at(temp.path(), &addr, USER).unwrap();
    let mut controller = sending_controller(&addr, open).await;
    let key = controller.workspace.selection.destination(false).unwrap();
    let epoch = controller.epoch;
    let submit = |edit| {
        Command::Send(
            epoch,
            key.clone(),
            Draft {
                text: "same text".into(),
                edit,
            },
            Vec::new(),
        )
    };
    controller.command(submit(1));
    finish(&mut controller).await;
    assert!(controller.snapshot().draft.text.is_empty());

    // The first acknowledgement can win the select before the UI has redrawn.
    controller.command(submit(1));
    if !controller.jobs.is_empty() {
        finish(&mut controller).await;
        timeout(WAIT, fixture).await.unwrap().unwrap();
        panic!("the server received two POSTs for the same editor revision");
    }
    assert!(open().pending_sends().unwrap().is_empty());
    assert!(controller.snapshot().draft.text.is_empty());

    let newer = Draft {
        text: "not ready".into(),
        edit: 2,
    };
    controller.command(Command::Edit(epoch, key.clone(), newer.clone()));
    controller.command(submit(1));
    assert!(
        controller.jobs.is_empty(),
        "a stale submit dispatched the newer edit"
    );
    assert_eq!(controller.snapshot().draft, newer);
    assert!(controller.fence_drafts());
    assert_eq!(open().try_draft(ROOM, None).unwrap(), "not ready");

    // Re-typing the same text is a new intent and must still work.
    controller.command(submit(3));
    finish(&mut controller).await;
    timeout(WAIT, fixture).await.unwrap().unwrap();
    assert!(controller.snapshot().draft.text.is_empty());
    assert!(open().pending_sends().unwrap().is_empty());
}

#[tokio::test]
async fn queued_submit_cannot_send_the_same_text_after_attachment_removal() {
    queued_submit_with_changed_attachments("same text", None).await;
}

#[tokio::test]
async fn queued_attachment_only_submit_cannot_send_a_replacement_file() {
    queued_submit_with_changed_attachments("", Some("replacementfile")).await;
}

#[tokio::test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered editor controls"]
async fn rendered_send_removal_and_queued_resubmit_use_each_editors_original_files() {
    use crate::{PostRow, Postroom, RoomRow, TeamRow, Ui};
    use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
    use slint::{ComponentHandle, ModelRc, VecModel, platform::PointerEventButton};

    assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
    i_slint_backend_testing::init_no_event_loop();
    let (addr, mut posts, fixture) = accept_two_submissions().await;
    let temp = tempfile::tempdir().unwrap();
    let open = || LocalState::open_at(temp.path(), &addr, USER).unwrap();
    let mut controller = sending_controller(&addr, open).await;
    controller.workspace.selection.thread(Some("root".into()));
    let editors = [
        ("Send", "channelfile", "channel text"),
        ("Send reply", "replyfile", "reply text"),
    ];
    for (i, (_, file, text)) in editors.iter().enumerate() {
        let key = controller.workspace.selection.destination(i == 1).unwrap();
        controller.save_uploaded_attachment(
            &key,
            FileInfo {
                id: file.to_string(),
                name: file.to_string(),
                size: None,
                mime_type: None,
            },
        );
        controller.edit(
            &key,
            Draft {
                text: text.to_string(),
                edit: 1,
            },
        );
    }

    let ui = Postroom::new().unwrap();
    ui.window().set_size(slint::PhysicalSize::new(1300, 840));
    ui.set_teams(ModelRc::new(VecModel::<TeamRow>::default()));
    ui.set_rooms(ModelRc::new(VecModel::<RoomRow>::default()));
    ui.set_posts(ModelRc::new(VecModel::<PostRow>::default()));
    ui.set_replies(ModelRc::new(VecModel::<PostRow>::default()));
    let state = Ui::default();
    let visibility = Visibility::default();
    let (send, mut commands) = mpsc::unbounded_channel();
    crate::wire_callbacks(&ui, &state, &send, &controller.navigation, &visibility);
    #[cfg(not(target_os = "linux"))]
    crate::wire_files(&ui, &state, &send, &visibility, &controller.navigation);
    #[cfg(target_os = "linux")]
    crate::file_portal::wire(
        &ui,
        &state,
        &send,
        &visibility,
        &controller.navigation,
        tokio::runtime::Handle::current(),
    );
    ui.show().unwrap();
    crate::render(
        &ui,
        &state,
        &controller.navigation,
        &visibility,
        controller.snapshot().into(),
    );
    mock_elapsed_time(Duration::from_millis(32));
    let click = |label: &str| {
        ElementHandle::find_by_accessible_label(&ui, label)
            .find(|item| item.accessible_role() == Some(AccessibleRole::Button))
            .unwrap_or_else(|| panic!("missing button {label}"))
            .mock_single_click(PointerEventButton::Left);
    };
    // Hold the next render. Both editors still show the original attachments
    // when the second Send is clicked, even though removal is already queued.
    for (i, (submit, file, text)) in editors.into_iter().enumerate() {
        click(submit);
        click(&format!("Remove attachment {file}"));
        click(submit);
        let first = commands.try_recv().unwrap();
        let remove = commands.try_recv().unwrap();
        let queued = commands.try_recv().unwrap();
        assert!(commands.try_recv().is_err());
        controller.command(first);
        controller.command(remove);
        finish(&mut controller).await;
        let payload = posts.try_recv().unwrap();
        assert_eq!(payload["file_ids"], json!([file]));
        assert_eq!(payload["message"], text);
        let root = (i == 1).then_some("root");
        assert_eq!(
            payload["root_id"].as_str().filter(|id| !id.is_empty()),
            root
        );
        controller.command(queued);
        assert!(
            controller.jobs.is_empty(),
            "a stale click dispatched a second POST"
        );
        assert!(controller.fence_drafts());
        assert_eq!(open().try_draft(ROOM, root).unwrap(), text);
        assert!(open().draft_file_ids(ROOM, root).unwrap().is_empty());
        assert!(open().pending_sends().unwrap().is_empty());
    }
    timeout(WAIT, fixture).await.unwrap().unwrap();
    assert!(posts.try_recv().is_err());
}

async fn accept_two_submissions() -> (
    String,
    mpsc::UnboundedReceiver<Value>,
    tokio::task::JoinHandle<()>,
) {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = format!("http://{}/", server.local_addr().unwrap());
    let (sent, posts) = tokio::sync::mpsc::unbounded_channel();
    let fixture = tokio::spawn(async move {
        get_draft_fixture(
            &server,
            "/api/v4/users/me",
            json!({"id": USER, "username": "fixture"}),
        )
        .await;
        for id in ["original", "next"] {
            let (mut conn, _) = server.accept().await.unwrap();
            let (line, body) = request(&mut conn).await;
            assert!(line.starts_with("POST /api/v4/posts "));
            let payload: Value = serde_json::from_str(&body).unwrap();
            sent.send(payload.clone()).unwrap();
            json_reply(
                conn,
                json!({
                    "id": id, "channel_id": ROOM, "user_id": USER,
                    "message": payload["message"],
                    "root_id": payload["root_id"].as_str().unwrap_or(""),
                    "file_ids": payload.get("file_ids").cloned().unwrap_or_else(|| json!([])),
                    "create_at": 9, "props": payload["props"]
                }),
            )
            .await;
        }
    });
    (addr, posts, fixture)
}

async fn queued_submit_with_changed_attachments(text: &str, replacement: Option<&str>) {
    const ORIGINAL: &str = "originalfile";
    let (addr, mut posts, fixture) = accept_two_submissions().await;
    let temp = tempfile::tempdir().unwrap();
    let open = || LocalState::open_at(temp.path(), &addr, USER).unwrap();
    let mut controller = sending_controller(&addr, open).await;
    let key = controller.workspace.selection.destination(false).unwrap();
    let epoch = controller.epoch;
    let upload = |id: &str| FileInfo {
        id: id.into(),
        name: id.into(),
        size: None,
        mime_type: None,
    };
    controller.save_uploaded_attachment(&key, upload(ORIGINAL));
    controller.edit(
        &key,
        Draft {
            text: text.into(),
            edit: 1,
        },
    );
    let first_frame = controller.snapshot();
    let submit = |frame: &Snapshot| {
        Command::Send(
            frame.epoch,
            key.clone(),
            frame.draft.clone(),
            frame
                .draft_files
                .iter()
                .map(|file| file.id.clone())
                .collect(),
        )
    };
    let first = submit(&first_frame);
    let queued = submit(&first_frame);
    controller.command(first);
    controller.command(Command::RemoveAttachment(
        epoch,
        key.clone(),
        ORIGINAL.into(),
    ));
    if let Some(id) = replacement {
        controller.save_uploaded_attachment(&key, upload(id));
    }
    finish(&mut controller).await;
    let original = posts.try_recv().unwrap();
    assert_eq!(original["file_ids"], json!([ORIGINAL]));
    assert_eq!(original["message"], text);
    assert_eq!(controller.snapshot().draft, first_frame.draft);

    // The second command from the first rendered frame runs after the ACK.
    controller.command(queued);
    if !controller.jobs.is_empty() {
        finish(&mut controller).await;
    }
    let unexpected = posts.try_recv();
    assert_eq!(
        unexpected,
        Err(tokio::sync::mpsc::error::TryRecvError::Empty),
        "the queued submit sent the changed draft"
    );
    assert!(open().pending_sends().unwrap().is_empty());
    assert_eq!(open().try_draft(ROOM, None).unwrap(), text);
    let expected_ids: Vec<&str> = replacement.into_iter().collect();
    assert_eq!(open().draft_file_ids(ROOM, None).unwrap(), expected_ids);

    // A new submit from the updated frame intentionally sends this draft.
    controller.command(submit(&controller.snapshot()));
    finish(&mut controller).await;
    let next = posts.try_recv().unwrap();
    assert_eq!(
        next.get("file_ids").cloned().unwrap_or_else(|| json!([])),
        json!(expected_ids)
    );
    assert_eq!(next["message"], text);
    assert_ne!(next["pending_post_id"], original["pending_post_id"]);
    timeout(WAIT, fixture).await.unwrap().unwrap();
}

#[tokio::test]
async fn dropped_reply_can_be_discarded_and_retried_without_reusing_the_attempt() {
    const ROOT: &str = "thread-root";
    const TEXT: &str = "reply survives outage";
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = format!("http://{}/", server.local_addr().unwrap());
    let fixture = tokio::spawn(async move {
        get_draft_fixture(
            &server,
            "/api/v4/users/me",
            json!({"id": USER, "username": "fixture"}),
        )
        .await;
        // Neither POST returns a response. Only the explicit retry reaches storage.
        for committed in [false, true] {
            let (mut conn, _) = server.accept().await.unwrap();
            let (line, body) = request(&mut conn).await;
            assert!(line.starts_with("POST /api/v4/posts "));
            let payload: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(payload["channel_id"], ROOM);
            assert_eq!(payload["root_id"], ROOT);
            assert_eq!(payload["message"], TEXT);
            drop(conn);

            let history = if committed {
                json!({"order":["retry"], "posts":{"retry":{
                    "id":"retry", "channel_id":ROOM, "root_id":ROOT, "user_id":USER,
                    "message":TEXT, "create_at":9, "props":payload["props"]
                }}})
            } else {
                json!({"order":[], "posts":{}})
            };
            get_draft_fixture(
                &server,
                "/api/v4/channels/test-room/posts?per_page=60",
                history,
            )
            .await;
        }
    });

    let temp = tempfile::tempdir().unwrap();
    let open = || LocalState::open_at(temp.path(), &addr, USER).unwrap();
    let mut controller = sending_controller(&addr, open).await;
    controller.workspace.selection.thread(Some(ROOT.into()));
    let channel = controller.workspace.selection.destination(false).unwrap();
    let thread = controller.workspace.selection.destination(true).unwrap();
    let draft = Draft {
        text: TEXT.into(),
        edit: 1,
    };
    let epoch = controller.epoch;
    controller.edit(
        &channel,
        Draft {
            text: "independent channel draft".into(),
            edit: 1,
        },
    );
    controller.command(Command::Send(
        epoch,
        thread.clone(),
        draft.clone(),
        Vec::new(),
    ));
    finish(&mut controller).await;
    let pending_id = || {
        open()
            .pending_send(ROOM, Some(ROOT))
            .unwrap()
            .unwrap()
            .pending_id
    };
    let first = pending_id();
    controller.command(Command::CheckDelivery(epoch, thread.clone(), first.clone()));
    finish(&mut controller).await;
    assert_eq!(
        controller.snapshot().thread_delivery.attempt.as_str(),
        first
    );
    controller.command(Command::Discard(epoch, thread.clone(), first.clone()));
    assert!(controller.jobs.is_empty());
    assert!(open().pending_sends().unwrap().is_empty());
    assert_eq!(open().try_draft(ROOM, Some(ROOT)).unwrap(), TEXT);
    assert_eq!(controller.snapshot().reply_draft, draft);

    controller.command(Command::Send(epoch, thread.clone(), draft, Vec::new()));
    finish(&mut controller).await;
    let retry = pending_id();
    assert_ne!(first, retry);
    // A delayed confirmation for the first attempt must leave this retry checkable.
    controller.command(Command::Discard(epoch, thread.clone(), first));
    assert_eq!(
        controller.snapshot().thread_delivery.attempt.as_str(),
        retry
    );
    controller.command(Command::CheckDelivery(epoch, thread, retry));
    finish(&mut controller).await;
    timeout(WAIT, fixture).await.unwrap().unwrap();
    assert!(open().pending_sends().unwrap().is_empty());
    assert!(open().try_draft(ROOM, Some(ROOT)).unwrap().is_empty());
    assert!(controller.snapshot().reply_draft.text.is_empty());
    assert_eq!(
        controller.snapshot().draft.text,
        "independent channel draft"
    );
    assert_eq!(
        open().try_draft(ROOM, None).unwrap(),
        "independent channel draft"
    );
}

#[tokio::test]
async fn restart_recovers_healthy_reply_alongside_corrupt_record() {
    use std::fs;

    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = format!("http://{}/", server.local_addr().unwrap());
    let fixture = tokio::spawn(async move {
        let (mut conn, _) = server.accept().await.unwrap();
        assert!(
            request(&mut conn)
                .await
                .0
                .starts_with("GET /api/v4/users/me ")
        );
        json_reply(conn, json!({"id": USER, "username": "fixture"})).await;
        let (mut conn, _) = server.accept().await.unwrap();
        let (line, _) = request(&mut conn).await;
        assert!(line.starts_with("GET /api/v4/channels/test-room/posts?per_page=60 "));
        let post = json!({
            "id": "accepted-reply", "channel_id": ROOM, "root_id": "healthy-thread",
            "user_id": USER, "message": "accepted once", "create_at": 9,
            "props": {"postroom_pending_id": "healthy-attempt"}
        });
        json_reply(
            conn,
            json!({"order": ["accepted-reply"], "posts": {"accepted-reply": post}}),
        )
        .await;
        assert!(
            timeout(Duration::from_millis(150), server.accept())
                .await
                .is_err()
        );
    });

    let temp = tempfile::tempdir().unwrap();
    let open = || LocalState::open_at(temp.path(), &addr, USER).unwrap();
    let mut store = open();
    let corrupt = PendingSend {
        pending_id: "corrupt-attempt".into(),
        channel_id: ROOM.into(),
        root_id: Some("corrupt-thread".into()),
        body: "private fixture text".into(),
        file_ids: vec![],
    };
    store.record_send(&corrupt).unwrap();
    // The fixture has one account directory and one destination file so far.
    let account = fs::read_dir(temp.path().join("drafts-v1"))
        .unwrap()
        .map(|entry| entry.unwrap())
        .find(|entry| entry.file_type().unwrap().is_dir())
        .unwrap();
    let corrupt_path = fs::read_dir(account.path())
        .unwrap()
        .map(|entry| entry.unwrap())
        .find(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
        .unwrap()
        .path();
    let mut corrupt_bytes = fs::read(&corrupt_path).unwrap();
    corrupt_bytes.pop();
    fs::write(&corrupt_path, &corrupt_bytes).unwrap();

    let healthy = PendingSend {
        pending_id: "healthy-attempt".into(),
        root_id: Some("healthy-thread".into()),
        body: "accepted once".into(),
        ..corrupt.clone()
    };
    let root = healthy.root_id.as_deref();
    let newer = "new unsent edit";
    store.set_draft(ROOM, root, &healthy.body).unwrap();
    store.record_send(&healthy).unwrap();
    store.set_draft(ROOM, root, newer).unwrap();
    drop(store);

    assert!(matches!(
        open().pending_sends(),
        Err(local_state::Error::InvalidLocalRecord)
    ));
    let mut controller = Controller {
        client: Some(
            timeout(WAIT, Client::resume(&addr, "synthetic-token"))
                .await
                .unwrap()
                .unwrap(),
        ),
        store: Some(open()),
        writer: Some(DraftWriter::start(open(), || {}).unwrap()),
        ..Controller::default()
    };
    controller.workspace.known_rooms.insert(ROOM.into());
    controller.workspace.selection.room(Some(ROOM.into()));
    controller
        .workspace
        .selection
        .thread(healthy.root_id.clone());
    let key = controller.workspace.selection.destination(true).unwrap();
    controller.restore_attempts();
    controller.ensure_draft(&key);
    let snapshot = controller.snapshot();
    assert_eq!(
        snapshot.thread_delivery.attempt.as_str(),
        healthy.pending_id,
        "a corrupt record must not hide the healthy attempt after restart"
    );
    assert!(
        snapshot
            .error
            .contains("A local draft or send record couldn’t be read.")
    );
    assert!(!snapshot.error.contains(&corrupt.body));
    assert_eq!(controller.workspace.drafts.attempts.len(), 1);

    controller.command(Command::CheckDelivery(
        controller.epoch,
        key,
        healthy.pending_id.clone(),
    ));
    finish(&mut controller).await;
    assert!(controller.snapshot().thread_delivery.attempt.is_empty());
    assert!(open().pending_send(ROOM, root).unwrap().is_none());
    assert_eq!(open().try_draft(ROOM, root).unwrap(), newer);
    assert_eq!(controller.snapshot().reply_draft.text, newer);

    controller.workspace.selection.thread(corrupt.root_id);
    let key = controller.workspace.selection.destination(true).unwrap();
    controller.send(
        key,
        Draft {
            text: "another send".into(),
            edit: 1,
        },
        Vec::new(),
    );
    assert!(controller.jobs.is_empty());
    assert_eq!(fs::read(corrupt_path).unwrap(), corrupt_bytes);
    timeout(WAIT, fixture).await.unwrap().unwrap();
}

#[test]
fn delivery_recovery_uses_check_action_without_overwriting_draft() {
    use crate::Postroom;
    use slint::{ComponentHandle, platform::WindowEvent};

    i_slint_backend_testing::init_no_event_loop();
    let ui = Postroom::new().unwrap();
    ui.window().set_size(slint::PhysicalSize::new(1180, 700));
    ui.show().unwrap();
    ui.set_signed_in(true);
    ui.set_selected_room(ROOM.into());
    ui.set_channel_delivery(DeliveryState {
        attempt: "attempt-a".into(),
        busy: false,
    });
    let checked = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let checks = checked.clone();
    ui.on_check_delivery(move |reply, id| {
        assert!(!reply);
        checks.borrow_mut().push(id.to_string());
    });
    let discarded = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let discards = discarded.clone();
    ui.on_discard_send(move |reply, id| {
        assert!(!reply);
        discards.borrow_mut().push(id.to_string());
    });
    ui.on_send_post(|_| panic!("check must not invoke send"));
    let key = |value: &str, down| {
        ui.window().dispatch_event(if down {
            WindowEvent::KeyPressed { text: value.into() }
        } else {
            WindowEvent::KeyReleased { text: value.into() }
        });
    };
    let press = |value: &str| {
        key(value, true);
        key(value, false);
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(32));
    };
    for _ in 0..40 {
        press("\t");
        press("a");
        if !ui.get_draft().is_empty() {
            break;
        }
    }
    assert_eq!(ui.get_draft(), "a");
    key("\u{11}", true);
    press("\n");
    key("\u{11}", false);
    assert_eq!(checked.borrow().as_slice(), ["attempt-a"]);
    assert_eq!(ui.get_draft(), "a");
    assert!(discarded.borrow().is_empty());
    ui.set_channel_delivery(DeliveryState {
        attempt: "attempt-a".into(),
        busy: true,
    });
    key("\u{11}", true);
    press("\n");
    key("\u{11}", false);
    assert_eq!(checked.borrow().len(), 1);

    // Optional debug build exercises the exact public accessible names by
    // mouse without assuming coordinates or changing production metadata.
    if option_env!("SLINT_EMIT_DEBUG_INFO") == Some("1") {
        use i_slint_backend_testing::ElementHandle;
        use slint::platform::PointerEventButton;
        let button = |label| {
            ElementHandle::find_by_accessible_label(&ui, label)
                .next()
                .unwrap_or_else(|| panic!("Missing {label}"))
        };
        assert_eq!(
            button("Waiting for delivery…").accessible_enabled(),
            Some(false)
        );
        ui.set_channel_delivery(DeliveryState {
            attempt: "attempt-a".into(),
            busy: false,
        });
        ui.set_draft("".into());
        button("Check delivery").mock_single_click(PointerEventButton::Left);
        assert_eq!(checked.borrow().as_slice(), ["attempt-a", "attempt-a"]);
        button("Discard pending send options").mock_single_click(PointerEventButton::Left);
        press("\n"); // Confirmation defaults to Cancel.
        assert!(discarded.borrow().is_empty());
        button("Discard pending send options").mock_single_click(PointerEventButton::Left);
        ui.set_channel_delivery(DeliveryState {
            attempt: "attempt-b".into(),
            busy: false,
        });
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(32));
        button("Discard pending send options").mock_single_click(PointerEventButton::Left);
        assert!(discarded.borrow().is_empty());
        button("Discard pending send").mock_single_click(PointerEventButton::Left);
        assert_eq!(discarded.borrow().as_slice(), ["attempt-b"]);
    }
    ui.hide().unwrap();
}

#[tokio::test]
async fn favorites_refresh_preserves_the_draft_and_discards_obsolete_scope() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", server.local_addr().unwrap());
    let fixture = tokio::spawn(async move {
        let (mut stream, _) = server.accept().await.unwrap();
        assert!(
            request(&mut stream)
                .await
                .0
                .starts_with("GET /api/v4/users/me ")
        );
        json_reply(stream, json!({"id": USER, "username": "fixture"})).await;
    });
    let mut controller = Controller {
        client: Some(Client::resume(&address, "fixture-token").await.unwrap()),
        ..Controller::default()
    };
    fixture.await.unwrap();
    controller.workspace.selection.team = "team".into();
    let room = |id: &str, team: &str| Room {
        id: id.into(),
        name: id.into(),
        team_id: team.into(),
        detail: String::new(),
        last_post_at: 0,
        direct: false,
        unread: 0,
        mentions: 0,
    };
    controller.workspace.install_rooms(vec![
        room("current", "team"),
        room("revoked", "team"),
        room("sibling", "other"),
    ]);
    let selection = controller.workspace.selection.clone();
    let destination = selection.destination(false).unwrap();
    let draft = Draft {
        text: "unfinished".into(),
        edit: 1,
    };
    controller
        .workspace
        .drafts
        .edit(&destination, draft.clone());

    let load = |epoch, generation, team: &str| {
        Job::Favorites(
            epoch,
            generation,
            team.into(),
            Ok(vec!["revoked".into(), "sibling".into(), "current".into()]),
        )
    };
    controller.complete(load(
        controller.epoch,
        controller.favorites_generation,
        "team",
    ));
    assert_eq!(controller.snapshot().favorites, ["revoked", "current"]);
    assert_eq!(controller.snapshot().draft, draft);
    assert_eq!(controller.snapshot().selection, selection);
    let obsolete = load(controller.epoch, controller.favorites_generation, "team");

    controller.live_event(Some(LiveEvent::MembershipChanged(Some("revoked".into()))));
    controller.complete(obsolete);
    assert_eq!(controller.snapshot().favorites, ["current"]);
    assert_eq!(controller.snapshot().draft, draft);
    assert_eq!(controller.snapshot().selection, selection);

    controller.complete(load(
        controller.epoch,
        controller.favorites_generation,
        "other",
    ));
    assert_eq!(controller.snapshot().favorites, ["current"]);
    controller.reset();
    controller.complete(load(0, controller.favorites_generation, "team"));
    assert!(controller.snapshot().favorites.is_empty());
}

#[tokio::test]
async fn uploaded_attachment_survives_reopening_draft_storage() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}/", server.local_addr().unwrap());
    let fixture = tokio::spawn(async move {
        let (mut conn, _) = server.accept().await.unwrap();
        assert!(
            request(&mut conn)
                .await
                .0
                .starts_with("GET /api/v4/users/me ")
        );
        json_reply(conn, json!({"id": USER, "username": "fixture"})).await;
        get_draft_membership(&server).await;
        let (mut conn, _) = server.accept().await.unwrap();
        let (line, bytes) = request(&mut conn).await;
        assert!(line.starts_with("POST /api/v4/files?channel_id=test-room&filename=fixture.txt "));
        assert_eq!(bytes, "fixture bytes");
        json_reply(
            conn,
            json!({"file_infos": [{"id": "fixturefile", "name": "fixture.txt"}]}),
        )
        .await;
        get_draft_fixture(
            &server,
            "/api/v4/users/me",
            json!({"id": USER, "username": "fixture"}),
        )
        .await;

        for attempt in 0..3 {
            get_draft_membership(&server).await;
            if attempt == 1 {
                let (mut conn, _) = server.accept().await.unwrap();
                assert_eq!(
                    request(&mut conn).await.0,
                    "GET /api/v4/files/fixturefile/info HTTP/1.1"
                );
                conn.write_all(b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").await.unwrap();
                continue;
            }
            get_draft_fixture(
                &server,
                "/api/v4/files/fixturefile/info",
                draft_fixture_info(),
            )
            .await;
            get_draft_membership(&server).await;
        }
        let (mut conn, _) = server.accept().await.unwrap();
        let (line, body) = request(&mut conn).await;
        assert_eq!(line, "POST /api/v4/posts HTTP/1.1");
        let payload: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(payload["message"], "");
        assert_eq!(payload["file_ids"], json!(["fixturefile"]));
        assert_eq!(payload["channel_id"], ROOM);
        json_reply(
            conn,
            json!({
                "id": "sent", "channel_id": ROOM, "user_id": USER, "message": "", "create_at": 9,
                "props": payload["props"], "file_ids": ["fixturefile"]
            }),
        )
        .await;
        assert!(
            timeout(Duration::from_millis(150), server.accept())
                .await
                .is_err()
        );
    });

    let temp = tempfile::tempdir().unwrap();
    let open = || LocalState::open_at(temp.path(), &address, USER).unwrap();
    let key = Destination {
        room: ROOM.into(),
        root: None,
    };
    let make = |client| {
        let mut controller = Controller {
            client: Some(client),
            store: Some(open()),
            writer: Some(DraftWriter::start(open(), || {}).unwrap()),
            ..Controller::default()
        };
        controller.workspace.known_rooms.insert(key.room.clone());
        controller.workspace.selection.room(Some(key.room.clone()));
        controller
    };
    let client = Client::resume(&address, "synthetic-token").await.unwrap();
    let mut before = make(client.clone());
    before.ensure_editors();
    let file = temp.path().join("fixture.txt");
    std::fs::write(&file, "fixture bytes").unwrap();
    let scope = AttachmentScope::capture(&before.snapshot(), before.intent, false).unwrap();
    before.command(Command::PickAttachments(scope, vec![file].into()));
    finish(&mut before).await;
    assert_eq!(before.snapshot().draft_files[0].id, "fixturefile");
    assert!(open().pending_sends().unwrap().is_empty());
    drop(before);

    let mut after = make(Client::resume(&address, "synthetic-token").await.unwrap());
    after.restore_attempts();
    after.ensure_editors();
    let text_draft = Draft {
        text: "Keep the file with this text".into(),
        edit: 1,
    };
    assert!(after.snapshot().draft_uploading);
    after.send(key.clone(), text_draft.clone(), vec!["fixturefile".into()]);
    assert!(open().pending_sends().unwrap().is_empty());
    finish(&mut after).await;
    assert_eq!(after.snapshot().draft_files[0].name, "fixture.txt");
    assert!(!after.snapshot().draft_uploading);
    assert_eq!(
        after
            .snapshot()
            .draft_files
            .first()
            .map(|file| file.id.as_str()),
        Some("fixturefile"),
        "an uploaded attachment should reopen without a send attempt"
    );
    assert!(open().pending_sends().unwrap().is_empty());

    after.send(key.clone(), text_draft, vec!["fixturefile".into()]);
    finish(&mut after).await;
    assert!(
        after
            .snapshot()
            .error
            .contains("Couldn’t verify saved attachments")
    );
    assert_eq!(open().draft_file_ids(ROOM, None).unwrap(), ["fixturefile"]);
    assert!(open().pending_sends().unwrap().is_empty());

    after.send(
        key,
        Draft {
            text: String::new(),
            edit: 2,
        },
        vec!["fixturefile".into()],
    );
    finish(&mut after).await;
    assert_eq!(open().pending_sends().unwrap()[0].file_ids, ["fixturefile"]);
    finish(&mut after).await;
    assert!(open().pending_sends().unwrap().is_empty());
    assert!(open().draft_file_ids(ROOM, None).unwrap().is_empty());
    assert!(after.snapshot().draft_files.is_empty());
    timeout(WAIT, fixture).await.unwrap().unwrap();
}

fn draft_fixture_info() -> Value {
    json!({
        "id": "fixturefile", "name": "fixture.txt", "user_id": USER,
        "channel_id": ROOM, "delete_at": 0
    })
}

async fn get_draft_fixture(server: &TcpListener, path: &str, body: Value) {
    let (mut conn, _) = server.accept().await.unwrap();
    assert_eq!(request(&mut conn).await.0, format!("GET {path} HTTP/1.1"));
    json_reply(conn, body).await;
}

async fn get_draft_membership(server: &TcpListener) {
    get_draft_fixture(
        server,
        &format!("/api/v4/channels/{ROOM}/members/{USER}"),
        json!({"user_id": USER, "channel_id": ROOM}),
    )
    .await;
}

#[tokio::test]
async fn stale_draft_file_verification_cannot_restore_removed_or_revoked_reply() {
    for revoke in [false, true] {
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}/", server.local_addr().unwrap());
        let fixture = tokio::spawn(async move {
            get_draft_fixture(
                &server,
                "/api/v4/users/me",
                json!({"id": USER, "username": "fixture"}),
            )
            .await;
            get_draft_membership(&server).await;
            get_draft_fixture(
                &server,
                "/api/v4/files/fixturefile/info",
                draft_fixture_info(),
            )
            .await;
            get_draft_fixture(
                &server,
                "/api/v4/posts/thread-root",
                json!({
                    "id": "thread-root", "channel_id": ROOM, "delete_at": 0
                }),
            )
            .await;
            get_draft_membership(&server).await;
            assert!(
                timeout(Duration::from_millis(150), server.accept())
                    .await
                    .is_err()
            );
        });
        let temp = tempfile::tempdir().unwrap();
        let open = || LocalState::open_at(temp.path(), &address, USER).unwrap();
        let root = Some("thread-root");
        open()
            .set_draft_file_ids(ROOM, root, &[], &["fixturefile".into()])
            .unwrap();
        let mut controller = Controller {
            client: Some(Client::resume(&address, "synthetic-token").await.unwrap()),
            store: Some(open()),
            writer: Some(DraftWriter::start(open(), || {}).unwrap()),
            ..Controller::default()
        };
        controller.workspace.known_rooms.insert(ROOM.into());
        controller.workspace.selection.room(Some(ROOM.into()));
        controller
            .workspace
            .selection
            .thread(root.map(str::to_owned));
        let key = controller.workspace.selection.destination(true).unwrap();
        controller.ensure_editors();
        assert!(controller.snapshot().draft_files.is_empty());
        assert!(controller.snapshot().reply_uploading);
        // The HTTP result has succeeded but has not reached the editor.
        let job = timeout(WAIT, controller.jobs.join_next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if revoke {
            controller.live_event(Some(LiveEvent::MembershipChanged(Some(ROOM.into()))));
        } else {
            controller.remove_attachment(&key, "fixturefile");
        }
        controller.complete(job);
        assert!(controller.snapshot().reply_files.is_empty());
        let saved = open().draft_file_ids(ROOM, root).unwrap();
        assert_eq!(saved.len(), usize::from(revoke));
        assert!(open().pending_sends().unwrap().is_empty());
        timeout(WAIT, fixture).await.unwrap().unwrap();
    }
}

async fn finish_logout(controller: &mut Controller) {
    let result = timeout(WAIT, controller.logout.as_mut().unwrap())
        .await
        .unwrap()
        .unwrap();
    controller.complete_logout(result);
}

pub(super) async fn logout_fixture(password: bool) -> (TcpListener, Client) {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/chat", server.local_addr().unwrap());
    let (login, secret, verb) = if password {
        (
            "fixture",
            "synthetic-password",
            "POST /chat/api/v4/users/login ",
        )
    } else {
        ("", "borrowed-token", "GET /chat/api/v4/users/me ")
    };
    let serve = async {
        let (mut conn, _) = server.accept().await.unwrap();
        assert!(request(&mut conn).await.0.starts_with(verb));
        let body = json!({"id":USER, "username":"fixture"}).to_string();
        conn.write_all(format!("HTTP/1.1 200 OK\r\nConnection: close\r\nToken: login-session\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
    };
    let ((), client) = tokio::join!(serve, Client::login(&url, login, secret));
    (server, client.unwrap())
}

#[tokio::test]
async fn unreadable_draft_keeps_editor_changes_and_blocks_close_without_overwriting_a_repaired_file()
 {
    use crate::{Postroom, RoomRow, TeamRow, Ui};
    use slint::{ModelRc, VecModel};
    use std::fs;

    i_slint_backend_testing::init_no_event_loop();
    let (_server, client) = logout_fixture(false).await;
    let temp = tempfile::tempdir().unwrap();
    let server = client.server().to_owned();
    let open = || LocalState::open_at(temp.path(), &server, USER).unwrap();
    open().set_draft(ROOM, None, "earlier draft").unwrap();
    let account = fs::read_dir(temp.path().join("drafts-v1"))
        .unwrap()
        .map(|item| item.unwrap().path())
        .find(|path| path.is_dir())
        .unwrap();
    let file = fs::read_dir(&account)
        .unwrap()
        .map(|item| item.unwrap().path())
        .find(|path| fs::read(path).is_ok_and(|v| v == b"earlier draft"))
        .unwrap();
    fs::write(&file, [0xff, 0x80]).unwrap();
    assert!(open().try_draft(ROOM, None).is_err());
    let mut controller = Controller {
        store: Some(open()),
        writer: Some(DraftWriter::start(open(), || {}).unwrap()),
        ..Controller::default()
    };
    controller.install_directory(tests::directory_fixture("alpha", &[ROOM]));
    controller.client = Some(client);
    let ui = Postroom::new().unwrap();
    ui.set_teams(ModelRc::new(VecModel::<TeamRow>::default()));
    ui.set_rooms(ModelRc::new(VecModel::<RoomRow>::default()));
    let state = Ui::default();
    let (send, mut commands) = mpsc::unbounded_channel();
    crate::wire_callbacks(
        &ui,
        &state,
        &send,
        &controller.navigation,
        &controller.visibility,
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
    let close = |c: &mut Controller| {
        let (response, mut result) = tokio::sync::oneshot::channel();
        c.command(Command::CheckDrafts(response));
        result.try_recv().unwrap()
    };
    render(&controller);
    assert_eq!(ui.get_selected_room(), ROOM);
    assert!(
        close(&mut controller),
        "a read failure alone is not a local edit"
    );
    for text in ["draft", "draft with latest changes"] {
        ui.invoke_change_draft(text.into(), false);
        controller.command(commands.try_recv().unwrap());
        assert!(
            !close(&mut controller),
            "the editor still holds an unsaved change"
        );
        render(&controller);
        assert_eq!(ui.get_draft(), text);
        assert_eq!(fs::read(&file).unwrap(), [0xff, 0x80]);
    }
    fs::write(&file, b"earlier draft").unwrap();
    assert!(!close(&mut controller));
    ui.invoke_send_post("draft with latest changes".into());
    controller.command(commands.try_recv().unwrap());
    assert!(controller.jobs.is_empty());
    assert_eq!(open().draft(ROOM, None), "earlier draft");
    assert_eq!(
        controller.snapshot().draft.text,
        "draft with latest changes"
    );
    fs::remove_file(file).unwrap();
    assert!(close(&mut controller));
    assert_eq!(open().draft(ROOM, None), "draft with latest changes");
}

#[tokio::test]
async fn quit_can_recover_an_unwritten_draft_when_startup_storage_returns() {
    for unseen in ["", "an older draft on disk"] {
        let (_server, client) = logout_fixture(false).await;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("unavailable");
        std::fs::write(&path, b"unavailable").unwrap();
        credentials::PROFILE
            .scope(path.clone(), async {
                let url = client.server().to_owned();
                assert!(credentials::open_account(&url, USER).is_err());
                let mut controller = Controller {
                    session: Some(credentials::temporary(&client)),
                    client: Some(client),
                    ..Controller::default()
                };
                let key = Destination {
                    room: ROOM.into(),
                    root: None,
                };
                controller.workspace.known_rooms.insert(key.room.clone());
                for (edit, text) in [(1, "first"), (2, "last change")] {
                    controller.edit(
                        &key,
                        Draft {
                            text: text.into(),
                            edit,
                        },
                    );
                }
                assert!(!controller.drafts_ready_for_exit());
                std::fs::remove_file(&path).unwrap();
                if !unseen.is_empty() {
                    credentials::open_account(&url, USER)
                        .unwrap()
                        .set_draft(ROOM, None, unseen)
                        .unwrap();
                }
                assert_eq!(controller.drafts_ready_for_exit(), unseen.is_empty());
                assert_eq!(
                    controller.workspace.drafts.entries[&key].text,
                    "last change"
                );
                let reopened = LocalState::open_at(&path, &url, USER).unwrap();
                assert_eq!(
                    reopened.try_draft(ROOM, None).unwrap(),
                    if unseen.is_empty() {
                        "last change"
                    } else {
                        unseen
                    }
                );
                assert_eq!(controller.drafts_ready_for_exit(), unseen.is_empty());
            })
            .await;
    }
}

async fn logout_locally(client: Client) -> Controller {
    let temp = tempfile::tempdir().unwrap();
    let url = client.server().to_owned();
    let open = |id| LocalState::open_at(temp.path(), &url, id).unwrap();
    let mut store = open(USER);
    store.set_draft(ROOM, None, "remove").unwrap();
    open("other").set_draft(ROOM, None, "retain").unwrap();
    let mut controller = Controller {
        session: Some(credentials::temporary(&client)),
        client: Some(client),
        store: Some(store),
        ..Controller::default()
    };
    credentials::PROFILE
        .scope(temp.path().to_owned(), async {
            controller.sign_out();
        })
        .await;
    assert!(controller.retirement.is_none());
    assert!(!controller.snapshot().signed_in);
    assert_eq!(open(USER).try_draft(ROOM, None).unwrap(), "");
    assert_eq!(open("other").draft(ROOM, None), "retain");
    controller
}

#[tokio::test]
async fn logout_restored_password_session_only() {
    let (server, original) = logout_fixture(true).await;
    assert!(original.is_login_session());
    let serve = async {
        let (mut conn, _) = server.accept().await.unwrap();
        assert!(
            request(&mut conn)
                .await
                .0
                .starts_with("GET /chat/api/v4/users/me ")
        );
        json_reply(conn, json!({"id":USER,"username":"fixture"})).await;
    };
    let ((), restored) = tokio::join!(
        serve,
        Client::resume_saved(
            original.server(),
            original.token(),
            USER,
            original.is_login_session()
        )
    );
    let mut controller = logout_locally(restored.unwrap()).await;
    let (mut conn, _) = timeout(WAIT, server.accept()).await.unwrap().unwrap();
    let (headers, body) = request_with_headers(&mut conn).await;
    assert!(headers.starts_with("POST /chat/api/v4/users/logout "));
    assert!(
        headers
            .lines()
            .any(|line| line.eq_ignore_ascii_case("authorization: Bearer login-session"))
    );
    assert!(body.is_empty());
    json_reply(conn, json!({"status":"OK"})).await;
    finish_logout(&mut controller).await;
    assert_eq!(controller.snapshot().status, "Server confirmed sign-out.");
    assert!(!controller.snapshot().busy);
    assert!(controller.jobs.is_empty());
}

#[tokio::test]
async fn logout_offline_does_not_block_cleanup() {
    let (server, client) = logout_fixture(true).await;
    drop(server);
    let mut controller = logout_locally(client).await;
    finish_logout(&mut controller).await;
    assert!(controller.snapshot().status.contains("may still be active"));
    assert!(!controller.snapshot().busy);
}

#[tokio::test]
async fn logout_timeout_preserves_local_failure() {
    let (server, client) = logout_fixture(true).await;
    let mut controller = Controller {
        session: Some(credentials::temporary(&client)),
        client: Some(client),
        ..Controller::default()
    };
    controller.sign_out();
    let (_stalled, _) = timeout(WAIT, server.accept()).await.unwrap().unwrap();
    finish_logout(&mut controller).await;
    assert!(controller.snapshot().error.contains("cleanup failed"));
    assert!(controller.snapshot().status.contains("may still be active"));
    assert!(!controller.snapshot().busy);
}

#[tokio::test]
async fn logout_borrowed_token_never_posts() {
    let (server, client) = logout_fixture(false).await;
    assert!(!client.is_login_session());
    assert!(client.logout_current_login().await.is_err());
    let controller = logout_locally(client).await;
    assert!(controller.logout.is_none());
    assert!(controller.snapshot().status.contains("left unchanged"));
    assert!(controller.jobs.is_empty());
    assert!(
        timeout(Duration::from_millis(100), server.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn logout_mismatched_saved_identity_is_rejected() {
    let (server, client) = logout_fixture(true).await;
    let serve = async {
        let (mut conn, _) = server.accept().await.unwrap();
        assert!(
            request(&mut conn)
                .await
                .0
                .starts_with("GET /chat/api/v4/users/me ")
        );
        json_reply(conn, json!({"id":"other","username":"fixture"})).await;
    };
    let ((), result) = tokio::join!(
        serve,
        Client::resume_saved(client.server(), client.token(), USER, true)
    );
    assert!(matches!(result, Err(Error::InvalidResponse)));
}

#[tokio::test]
async fn logout_invalid_acknowledgement_is_unconfirmed() {
    let (server, client) = logout_fixture(true).await;
    let mut controller = logout_locally(client).await;
    let (mut conn, _) = timeout(WAIT, server.accept()).await.unwrap().unwrap();
    assert!(
        request(&mut conn)
            .await
            .0
            .starts_with("POST /chat/api/v4/users/logout ")
    );
    json_reply(conn, json!({"status":"failed"})).await;
    finish_logout(&mut controller).await;
    assert!(controller.snapshot().status.contains("may still be active"));
}

// Unit tests must never open a native credential store or a user's draft directory.
// Keep the fixture local to the task that drives the controller.
pub(super) mod credentials {
    use super::{
        Client, RuntimeBinding,
        session_binding::{Catalog, Remember, Sessions},
    };
    use local_state::{
        Error, LocalState, Result, SavedSession, SessionHandle, SessionIndex, SessionRemoval,
    };
    use std::{
        cell::{Cell, RefCell},
        future::Future,
        sync::{Arc, Mutex},
    };

    pub(super) struct Deletion {
        pub(super) available: Cell<bool>,
        pub(super) old_entry: Cell<bool>,
    }

    pub(super) const NEXT_USER: &str = "next-isolated-user";

    #[derive(Clone)]
    pub(in crate::controller) struct FixtureContinuity {
        profile: std::sync::Weak<SharedProfileInner>,
        account: String,
        sign_outs: std::collections::HashSet<SessionHandle>,
    }

    #[derive(Clone)]
    pub(in crate::controller) struct FixtureRestoreReceipt {
        handle: SessionHandle,
        revision: u64,
        address: local_state::DraftAddress,
        text: String,
    }

    pub(super) struct SavedProfiles {
        pub(super) active: Option<SessionHandle>,
        pub(super) entries: Vec<(SessionHandle, SavedSession)>,
        pub(super) current_known: bool,
        pub(super) uncertain: Option<SessionHandle>,
    }

    tokio::task_local! {
        pub(super) static PROFILE: std::path::PathBuf;
        pub(super) static CALLS: RefCell<Vec<&'static str>>;
        pub(super) static DELETION: Deletion;
        pub(super) static PROFILES: RefCell<SavedProfiles>;
    }

    #[derive(Clone)]
    pub(crate) struct SharedProfile(Arc<SharedProfileInner>);

    struct SharedProfileInner {
        directory: Arc<tempfile::TempDir>,
        selection: Mutex<Selection>,
        temporary: Mutex<Option<(String, String)>>,
        after_index_snapshot: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        unreadable_once: Mutex<Option<SessionHandle>>,
        restore_error_after_write: std::sync::atomic::AtomicBool,
        add_rollback_unavailable: std::sync::atomic::AtomicBool,
    }

    #[derive(Default)]
    enum ReauthIndexFault {
        #[default]
        Disabled,
        AfterReplacement,
        NextRead(tokio::task::Id),
        Observed,
    }

    struct Selection {
        profiles: SavedProfiles,
        reauth_index_fault: ReauthIndexFault,
        revision: u64,
        manual_login: Option<(SessionHandle, SavedSession)>,
        sign_outs: std::collections::HashSet<SessionHandle>,
    }

    impl Selection {
        fn select(&mut self, choice: Option<SessionHandle>) {
            if self.profiles.active != choice {
                self.profiles.active = choice;
                self.revision += 1;
            }
        }

        fn remember_new_fixture(
            &mut self,
            saved: &SavedSession,
            require_single_profile: bool,
        ) -> Result<Option<SessionHandle>> {
            if let Some((handle, _)) = self
                .profiles
                .entries
                .iter()
                .find(|(_, old)| old.server == saved.server && old.user_id == saved.user_id)
            {
                return Err(Error::SessionScopeConflict {
                    remembered: Some(handle.clone()),
                });
            }
            if require_single_profile && self.profiles.entries.len() != 1 {
                return Ok(None);
            }
            let Some((handle, expected)) = self.manual_login.as_ref() else {
                return Ok(None);
            };
            if saved.server != expected.server
                || saved.user_id != expected.user_id
                || saved.token != expected.token
                || saved.login_session != expected.login_session
                || self.profiles.entries.iter().any(|(old, _)| old == handle)
            {
                return Ok(None);
            }
            let (handle, saved) = self.manual_login.take().unwrap();
            self.profiles.entries.push((handle.clone(), saved));
            Ok(Some(handle))
        }
    }

    tokio::task_local! {
        static SHARED_PROFILE: SharedProfile;
    }

    thread_local! {
        static SLINT_CALLBACK_PROFILE: RefCell<Option<SharedProfile>> = const { RefCell::new(None) };
    }

    impl SharedProfile {
        fn is_loopback(saved: &SavedSession) -> bool {
            Self::is_loopback_fixture(saved, "POSTROOM_TEST_HTTPS_INSTALLATION")
        }

        fn is_loopback_fixture(saved: &SavedSession, https_installation: &str) -> bool {
            let url = url::Url::parse(&saved.server).unwrap();
            let fixture = match (url.scheme(), url.host_str()) {
                ("https", Some("postroom-a.localhost" | "postroom-b.localhost")) => {
                    url.port().is_some_and(|port| port >= 1024)
                        && url.path() == "/mattermost"
                        && url.query().is_none()
                        && url.fragment().is_none()
                        && std::env::var(https_installation).as_deref() == Ok(saved.server.as_str())
                }
                ("http", Some("127.0.0.1")) => url.port().is_some(),
                ("https", Some("localhost" | "127.0.0.1")) => {
                    url.port().is_some_and(|port| port >= 1024)
                        && url.path() == "/mattermost"
                        && url.query().is_none()
                        && url.fragment().is_none()
                        && std::env::var(https_installation).as_deref() == Ok(saved.server.as_str())
                }
                _ => false,
            };
            fixture
                && url.username().is_empty()
                && url.password().is_none()
                && !saved.token.is_empty()
        }

        pub(crate) fn new(entries: Vec<(SessionHandle, SavedSession)>) -> Self {
            assert!(
                entries.iter().all(|(_, saved)| Self::is_loopback(saved)),
                "shared test credentials must address explicit loopback fixtures"
            );
            Self::with_catalog(Arc::new(tempfile::tempdir().unwrap()), entries, None, 0)
        }

        // Keep the draft directory but rebuild the fake catalog's mutable state.
        pub(in crate::controller) fn reopen_catalog(&self) -> Self {
            let state = self.0.selection.lock().unwrap();
            assert!(state.profiles.current_known && state.manual_login.is_none());
            let entries = state
                .profiles
                .entries
                .iter()
                .map(|(handle, saved)| {
                    (
                        handle.clone(),
                        SavedSession {
                            server: saved.server.clone(),
                            user_id: saved.user_id.clone(),
                            token: saved.token.clone(),
                            login_session: saved.login_session,
                        },
                    )
                })
                .collect();
            Self::with_catalog(
                self.0.directory.clone(),
                entries,
                state.profiles.active.clone(),
                state.revision,
            )
        }

        fn with_catalog(
            directory: Arc<tempfile::TempDir>,
            entries: Vec<(SessionHandle, SavedSession)>,
            active: Option<SessionHandle>,
            revision: u64,
        ) -> Self {
            Self(Arc::new(SharedProfileInner {
                directory,
                temporary: Mutex::new(None),
                after_index_snapshot: Mutex::new(None),
                unreadable_once: Mutex::new(None),
                restore_error_after_write: std::sync::atomic::AtomicBool::new(false),
                add_rollback_unavailable: Default::default(),
                selection: Mutex::new(Selection {
                    profiles: SavedProfiles {
                        active,
                        entries,
                        current_known: true,
                        uncertain: None,
                    },
                    revision,
                    reauth_index_fault: ReauthIndexFault::default(),
                    manual_login: None,
                    sign_outs: Default::default(),
                }),
            }))
        }

        pub(crate) fn set_add_rollback_unavailable(&self, unavailable: bool) {
            self.0
                .add_rollback_unavailable
                .store(unavailable, std::sync::atomic::Ordering::Release);
        }

        pub(super) fn set_index_available(&self, available: bool) {
            self.0.selection.lock().unwrap().profiles.current_known = available;
        }

        pub(super) fn fail_next_load(&self, handle: SessionHandle) {
            assert!(
                self.0
                    .unreadable_once
                    .lock()
                    .unwrap()
                    .replace(handle)
                    .is_none()
            );
        }

        pub(crate) async fn scope<T>(&self, work: impl Future<Output = T>) -> T {
            SHARED_PROFILE.scope(self.clone(), work).await
        }

        pub(in crate::controller) fn allow_manual_login(
            &self,
            handle: SessionHandle,
            saved: SavedSession,
        ) {
            assert!(Self::is_loopback(&saved));
            let mut state = self.0.selection.lock().unwrap();
            assert!(state.manual_login.is_none());
            state.manual_login = Some((handle, saved));
        }

        pub(in crate::controller) fn allow_second_https_fixture_login(
            &self,
            handle: SessionHandle,
            saved: SavedSession,
        ) {
            assert!(Self::is_loopback_fixture(
                &saved,
                "POSTROOM_TEST_HTTPS_SECOND_INSTALLATION"
            ));
            let mut state = self.0.selection.lock().unwrap();
            let [(_, source)] = state.profiles.entries.as_slice() else {
                panic!("the two-installation fixture starts with one saved account");
            };
            for entry in [source, &saved] {
                let address = url::Url::parse(&entry.server).unwrap();
                assert_eq!(address.scheme(), "https");
                assert!(crate::login_form::handoff_installation(&entry.server));
            }
            assert_ne!(source.server, saved.server);
            assert!(state.manual_login.is_none());
            state.manual_login = Some((handle, saved));
        }

        /// Slint polls its event listener separately from the scenario future.
        /// Carry the fixture into jobs that listener starts in the TLS child.
        pub(in crate::controller) async fn scope_two_installation_slint<T>(
            &self,
            work: impl Future<Output = T>,
        ) -> T {
            assert_eq!(
                std::env::var("POSTROOM_TEST_TLS_TRUST").as_deref(),
                Ok("trusted")
            );
            let _binding = self.bind_slint_callbacks();
            self.scope(work).await
        }

        pub(in crate::controller) fn bind_first_loopback_login_slint(&self) -> impl Drop {
            {
                let selection = self.0.selection.lock().unwrap();
                assert!(selection.profiles.entries.is_empty());
                let (_, expected) = selection.manual_login.as_ref().unwrap();
                assert!(expected.server.starts_with("http://") && Self::is_loopback(expected));
            }
            self.bind_slint_callbacks()
        }

        fn bind_slint_callbacks(&self) -> impl Drop {
            struct ThreadBinding(std::marker::PhantomData<std::rc::Rc<()>>);
            impl Drop for ThreadBinding {
                fn drop(&mut self) {
                    drop(SLINT_CALLBACK_PROFILE.with(|profile| profile.borrow_mut().take()));
                }
            }
            SLINT_CALLBACK_PROFILE.with(|profile| {
                let mut profile = profile.borrow_mut();
                assert!(profile.is_none());
                *profile = Some(self.clone());
            });
            ThreadBinding(std::marker::PhantomData)
        }

        /// Carry this fixture into a task that reads and verifies remembered accounts.
        pub(crate) fn spawn<F>(&self, work: F) -> tokio::task::JoinHandle<F::Output>
        where
            F: Future + Send + 'static,
            F::Output: Send + 'static,
        {
            tokio::spawn(SHARED_PROFILE.scope(self.clone(), work))
        }

        pub(in crate::controller) fn fail_next_restore_after_write(&self) {
            self.0
                .restore_error_after_write
                .store(true, std::sync::atomic::Ordering::Release);
        }

        pub(in crate::controller) fn set_catalog_available(&self, available: bool) {
            self.0.selection.lock().unwrap().profiles.current_known = available;
        }

        pub(in crate::controller) fn fail_first_index_after_reauth(&self) {
            let mut state = self.0.selection.lock().unwrap();
            assert!(matches!(
                state.reauth_index_fault,
                ReauthIndexFault::Disabled
            ));
            state.reauth_index_fault = ReauthIndexFault::AfterReplacement;
        }

        pub(in crate::controller) fn observed_reauth_index_failure(&self) -> bool {
            matches!(
                self.0.selection.lock().unwrap().reauth_index_fault,
                ReauthIndexFault::Observed
            )
        }

        pub(in crate::controller) fn after_next_index_snapshot(
            &self,
            observe: impl FnOnce() + Send + 'static,
        ) {
            assert!(
                self.0
                    .after_index_snapshot
                    .lock()
                    .unwrap()
                    .replace(Box::new(observe))
                    .is_none()
            );
        }

        pub(in crate::controller) fn remember_after_expiry(
            &self,
            renewed: SessionHandle,
            saved: SavedSession,
        ) {
            assert!(Self::is_loopback(&saved));
            let mut state = self.0.selection.lock().unwrap();
            assert!(state.profiles.entries.iter().all(|(handle, entry)| {
                handle != &renewed
                    && (entry.server != saved.server || entry.user_id != saved.user_id)
            }));
            state.profiles.entries.push((renewed, saved));
        }
    }

    /// Use for each dispatcher-owned task that calls the synthetic catalog,
    /// including the worker loop. Other controller tests keep their old scopes.
    pub(crate) fn spawn_with_catalog<F>(work: F) -> tokio::task::JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let profile = SHARED_PROFILE
            .try_with(Clone::clone)
            .ok()
            .or_else(|| SLINT_CALLBACK_PROFILE.with(|profile| profile.borrow().clone()));
        match profile {
            Some(profile) => profile.spawn(work),
            None => tokio::spawn(work),
        }
    }

    pub(crate) fn set_shared_active_if(
        target: &SessionHandle,
        expected: Option<&SessionHandle>,
        revision: u64,
    ) -> Option<bool> {
        SHARED_PROFILE
            .try_with(|profile| {
                let mut state = profile.0.selection.lock().unwrap();
                if state.revision != revision
                    || state.profiles.active.as_ref() != expected
                    || !state
                        .profiles
                        .entries
                        .iter()
                        .any(|(handle, _)| handle == target)
                {
                    return false;
                }
                state.select(Some(target.clone()));
                true
            })
            .ok()
    }

    fn with_profiles<T>(read: impl FnOnce(&SavedProfiles, u64) -> T) -> Option<T> {
        if let Ok(profile) = SHARED_PROFILE.try_with(Clone::clone) {
            let state = profile.0.selection.lock().unwrap();
            return Some(read(&state.profiles, state.revision));
        }
        PROFILES.try_with(|state| read(&state.borrow(), 0)).ok()
    }

    #[derive(Default)]
    pub(crate) struct FakeCatalog;

    impl FakeCatalog {
        pub(in crate::controller) fn continuity(
            &self,
            handle: &SessionHandle,
        ) -> Result<Option<FixtureContinuity>> {
            SHARED_PROFILE
                .try_with(|profile| {
                    let state = profile.0.selection.lock().unwrap();
                    if !state.profiles.current_known {
                        return Err(Error::CredentialStoreAccessFailed);
                    }
                    Ok(state
                        .profiles
                        .entries
                        .iter()
                        .any(|(saved, _)| saved == handle)
                        .then(|| FixtureContinuity {
                            profile: Arc::downgrade(&profile.0),
                            account: handle.account_key().into(),
                            sign_outs: state
                                .sign_outs
                                .iter()
                                .filter(|entry| entry.account_key() == handle.account_key())
                                .cloned()
                                .collect(),
                        }))
                })
                .unwrap_or(Ok(None))
        }

        pub(in crate::controller) fn open_local_state_with_continuity(
            &self,
            handle: &SessionHandle,
            server: &str,
            user: &str,
        ) -> Result<Option<(LocalState, Option<FixtureContinuity>)>> {
            SHARED_PROFILE
                .try_with(|profile| {
                    let state = profile.0.selection.lock().unwrap();
                    if !state.profiles.current_known {
                        return Err(Error::CredentialStoreAccessFailed);
                    }
                    if !state.profiles.entries.iter().any(|(current, saved)| {
                        current == handle && saved.server == server && saved.user_id == user
                    }) {
                        return Ok(None);
                    }
                    let proof = FixtureContinuity {
                        profile: Arc::downgrade(&profile.0),
                        account: handle.account_key().into(),
                        sign_outs: state
                            .sign_outs
                            .iter()
                            .filter(|entry| entry.account_key() == handle.account_key())
                            .cloned()
                            .collect(),
                    };
                    Ok(Some((
                        LocalState::open_at(profile.0.directory.path(), server, user)?,
                        Some(proof),
                    )))
                })
                .unwrap_or_else(|_| {
                    self.open_local_state(handle, server, user)
                        .map(|opened| opened.map(|store| (store, None)))
                })
        }

        pub(in crate::controller) fn confirms_continuity(
            &self,
            proof: &FixtureContinuity,
            handle: &SessionHandle,
        ) -> Result<bool> {
            Ok(self.continuity(handle)?.is_some_and(|current| {
                current.profile.ptr_eq(&proof.profile)
                    && current.account == proof.account
                    && current.sign_outs == proof.sign_outs
            }))
        }

        pub(in crate::controller) fn restore_retained_draft(
            &self,
            proof: &FixtureContinuity,
            handle: &SessionHandle,
            revision: u64,
            store: &mut LocalState,
            address: &local_state::DraftAddress,
            text: &str,
        ) -> Result<crate::controller::runtime::RetainedDraftRestore> {
            use crate::controller::runtime::RetainedDraftRestore;
            if !self.confirms_continuity(proof, handle)? {
                return Ok(RetainedDraftRestore::Stale);
            }
            SHARED_PROFILE
                .try_with(|profile| {
                    let state = profile.0.selection.lock().unwrap();
                    if state.profiles.active.as_ref() != Some(handle) || state.revision != revision
                    {
                        return Ok(RetainedDraftRestore::Stale);
                    }
                    // The real empty-draft transaction is covered by local-state.
                    let room = &address.room_id;
                    let root = address.root_id.as_deref();
                    let (draft, files, pending) = store.draft_with_pending_send(room, root)?;
                    if !draft.is_empty() || !files.is_empty() || pending.is_some() {
                        return Ok(RetainedDraftRestore::DraftOccupied);
                    }
                    if !store.recover_draft(room, root, "", text)? {
                        return Ok(RetainedDraftRestore::DraftOccupied);
                    }
                    if profile
                        .0
                        .restore_error_after_write
                        .swap(false, std::sync::atomic::Ordering::AcqRel)
                    {
                        return Ok(RetainedDraftRestore::SyncUnconfirmed(
                            FixtureRestoreReceipt {
                                handle: handle.clone(),
                                revision,
                                address: address.clone(),
                                text: text.to_owned(),
                            },
                        ));
                    }
                    Ok(RetainedDraftRestore::Restored)
                })
                .unwrap_or(Err(Error::CredentialStoreAccessFailed))
        }

        pub(in crate::controller) fn confirm_retained_restore(
            &self,
            proof: &FixtureContinuity,
            store: &LocalState,
            receipt: &FixtureRestoreReceipt,
        ) -> Result<crate::controller::runtime::RetainedDraftRestore> {
            use crate::controller::runtime::RetainedDraftRestore;
            if !self.confirms_continuity(proof, &receipt.handle)? {
                return Ok(RetainedDraftRestore::Stale);
            }
            SHARED_PROFILE
                .try_with(|profile| {
                    let state = profile.0.selection.lock().unwrap();
                    if state.profiles.active.as_ref() != Some(&receipt.handle)
                        || state.revision != receipt.revision
                    {
                        return Ok(RetainedDraftRestore::Stale);
                    }
                    let (draft, files, pending) = store.draft_with_pending_send(
                        &receipt.address.room_id,
                        receipt.address.root_id.as_deref(),
                    )?;
                    if draft != receipt.text || !files.is_empty() || pending.is_some() {
                        return Ok(RetainedDraftRestore::DraftOccupied);
                    }
                    if profile
                        .0
                        .restore_error_after_write
                        .swap(false, std::sync::atomic::Ordering::AcqRel)
                    {
                        return Ok(RetainedDraftRestore::SyncUnconfirmed(receipt.clone()));
                    }
                    Ok(RetainedDraftRestore::Restored)
                })
                .unwrap_or(Err(Error::CredentialStoreAccessFailed))
        }

        pub(in crate::controller) fn forget_unaccepted_add(
            &self,
            handle: &SessionHandle,
            source: &SessionHandle,
            revision: u64,
        ) -> Result<SessionRemoval> {
            SHARED_PROFILE
                .try_with(|profile| {
                    if profile
                        .0
                        .add_rollback_unavailable
                        .load(std::sync::atomic::Ordering::Acquire)
                    {
                        return Err(Error::CredentialStoreAccessFailed);
                    }
                    let mut state = profile.0.selection.lock().unwrap();
                    if handle == source
                        || state.profiles.active.as_ref() != Some(source)
                        || state.revision != revision
                    {
                        return Ok(SessionRemoval::Stale);
                    }
                    let Some(position) = state
                        .profiles
                        .entries
                        .iter()
                        .position(|(current, _)| current == handle)
                    else {
                        return Ok(SessionRemoval::Stale);
                    };
                    state.profiles.entries.remove(position);
                    Ok(SessionRemoval::Removed)
                })
                .unwrap_or(Err(Error::CredentialStoreAccessFailed))
        }

        pub(in crate::controller) fn replace_selected_after_reauth(
            &self,
            saved: &SavedSession,
            expected: &SessionHandle,
            revision: u64,
        ) -> Result<Option<SessionHandle>> {
            SHARED_PROFILE
                .try_with(|profile| {
                    let mut state = profile.0.selection.lock().unwrap();
                    if state.profiles.active.as_ref() != Some(expected)
                        || state.revision != revision
                    {
                        return Ok(None);
                    }
                    let Some(position) =
                        state.profiles.entries.iter().position(|(handle, entry)| {
                            handle == expected
                                && entry.server == saved.server
                                && entry.user_id == saved.user_id
                        })
                    else {
                        return Ok(None);
                    };
                    let Some((replacement, verified)) = &state.manual_login else {
                        return Ok(None);
                    };
                    if verified.server != saved.server
                        || verified.user_id != saved.user_id
                        || verified.token != saved.token
                        || verified.login_session != saved.login_session
                        || state
                            .profiles
                            .entries
                            .iter()
                            .any(|(handle, _)| handle == replacement)
                    {
                        return Ok(None);
                    }
                    let (replacement, verified) = state.manual_login.take().unwrap();
                    state.profiles.entries[position] = (replacement.clone(), verified);
                    state.select(Some(replacement.clone()));
                    if matches!(state.reauth_index_fault, ReauthIndexFault::AfterReplacement) {
                        state.reauth_index_fault = ReauthIndexFault::NextRead(tokio::task::id());
                    }
                    Ok(Some(replacement))
                })
                .unwrap_or(Err(Error::CredentialStoreAccessFailed))
        }

        pub(in crate::controller) fn remember_new_for_switch(
            &self,
            saved: &SavedSession,
            expected: &SessionHandle,
            revision: u64,
        ) -> Result<Option<SessionHandle>> {
            SHARED_PROFILE
                .try_with(|profile| {
                    let mut state = profile.0.selection.lock().unwrap();
                    if state.profiles.active.as_ref() != Some(expected)
                        || state.revision != revision
                    {
                        return Ok(None);
                    }
                    if profile
                        .0
                        .temporary
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|(server, user)| {
                            *server == saved.server && *user == saved.user_id
                        })
                    {
                        return Err(Error::SessionScopeConflict { remembered: None });
                    }
                    state.remember_new_fixture(saved, true)
                })
                .unwrap_or(Ok(None))
        }
    }

    impl crate::accounts::Account<SessionHandle> {
        pub(crate) fn remembered_fixture_rows(
            require_success: bool,
        ) -> Result<(SessionIndex, Vec<Self>)> {
            SHARED_PROFILE
                .try_with(|_| ())
                .map_err(|_| Error::CredentialStoreAccessFailed)?;
            let catalog = FakeCatalog;
            crate::accounts::read_remembered_rows(
                || catalog.index(),
                |handle| catalog.load(handle),
                require_success,
            )
        }
    }

    #[tokio::test]
    async fn remembered_rows_and_pair_verification_share_the_spawned_fixture() {
        use super::account_switch::{SAME_USER, Server};

        let a = Server::start("rows-a-token").await;
        let b = Server::start("rows-b-token").await;
        let a_handle = super::session_handle(1, 1);
        let b_handle = super::session_handle(2, 1);
        let saved = |server: &Server| SavedSession {
            server: server.origin.clone(),
            user_id: SAME_USER.into(),
            token: server.token.into(),
            login_session: false,
        };
        let profile = SharedProfile::new(vec![
            (a_handle.clone(), saved(&a)),
            (b_handle.clone(), saved(&b)),
        ]);
        profile
            .scope(async { assert!(FakeCatalog.set_active(&a_handle).unwrap()) })
            .await;

        assert!(matches!(
            crate::accounts::remembered_rows(),
            Err(Error::CredentialStoreAccessFailed)
        ));
        profile
            .spawn(async move {
                let (index, mut rows) = crate::accounts::remembered_rows().unwrap();
                assert_eq!(index.active.as_ref(), Some(&a_handle));
                assert_eq!(index.profiles, [a_handle.clone(), b_handle]);
                assert!(crate::accounts::verify_handoff_pair(&index, &mut rows, &a_handle).await);
                assert!(
                    rows.iter()
                        .all(|entry| entry.row.login.as_str() == "fixture")
                );
                assert_eq!(
                    FakeCatalog.index().unwrap().active_revision,
                    index.active_revision
                );
            })
            .await
            .unwrap();
        a.finish_and_assert_posts(&[]).await;
        b.finish_and_assert_posts(&[]).await;
    }

    fn log(call: &'static str) {
        let _ = CALLS.try_with(|calls| calls.borrow_mut().push(call));
    }

    pub(in crate::controller) fn verified(client: &Client) -> SavedSession {
        SavedSession {
            server: client.server().into(),
            user_id: client.me().id.clone(),
            token: client.token().into(),
            login_session: client.is_login_session(),
        }
    }

    pub(super) fn temporary(client: &Client) -> RuntimeBinding {
        match Sessions::with_catalog(FakeCatalog)
            .remember_verified(&verified(client), None)
            .unwrap()
        {
            Remember::SessionOnly(binding) => binding,
            _ => panic!("expected a temporary binding"),
        }
    }

    pub(super) fn open_account(server: &str, user: &str) -> Result<LocalState> {
        if let Ok(result) = SHARED_PROFILE.try_with(|profile| {
            let allowed = profile
                .0
                .selection
                .lock()
                .unwrap()
                .profiles
                .entries
                .iter()
                .any(|(_, saved)| saved.server == server && saved.user_id == user);
            let temporary = profile.0.temporary.lock().unwrap();
            if !allowed
                && !temporary
                    .as_ref()
                    .is_some_and(|(address, id)| address == server && id == user)
            {
                return Err(Error::CredentialStoreAccessFailed);
            }
            LocalState::open_at(profile.0.directory.path(), server, user)
        }) {
            return result;
        }
        PROFILE
            .try_with(|dir| LocalState::open_at(dir, server, user))
            .unwrap_or(Err(Error::DataDirectoryUnavailable))
    }

    impl Catalog for FakeCatalog {
        type Temporary = (String, String);
        type Store = LocalState;

        fn migrate_legacy(&self) -> Result<()> {
            with_profiles(|_, _| ()).ok_or_else(|| {
                log("read denied");
                Error::CredentialStoreAccessFailed
            })
        }

        fn index(&self) -> Result<SessionIndex> {
            if SHARED_PROFILE
                .try_with(|profile| {
                    let mut state = profile.0.selection.lock().unwrap();
                    // Reject the replacing dispatcher's next read. An unrelated
                    // Accounts refresh must not consume this one-shot failure.
                    if matches!(state.reauth_index_fault, ReauthIndexFault::NextRead(id)
                    if Some(id) == tokio::task::try_id())
                    {
                        state.reauth_index_fault = ReauthIndexFault::Observed;
                        true
                    } else {
                        false
                    }
                })
                .unwrap_or(false)
            {
                return Err(Error::DraftIo(std::io::Error::other(
                    "fixture reauth index read failed",
                )));
            }
            let index = with_profiles(|state, revision| {
                if !state.current_known {
                    return Err(Error::DraftIo(std::io::Error::other("fixture unavailable")));
                }
                Ok(SessionIndex {
                    active: state.active.clone(),
                    active_revision: revision,
                    profiles: state
                        .entries
                        .iter()
                        .map(|(handle, _)| handle.clone())
                        .collect(),
                })
            })
            .unwrap_or(Ok(SessionIndex {
                active: None,
                active_revision: 0,
                profiles: vec![],
            }));
            // The snapshot is already copied and the selection lock released.
            if let Ok(Some(observe)) = SHARED_PROFILE
                .try_with(|profile| profile.0.after_index_snapshot.lock().unwrap().take())
            {
                observe();
            }
            index
        }

        fn load(&self, handle: &SessionHandle) -> Result<Option<SavedSession>> {
            if SHARED_PROFILE
                .try_with(|profile| {
                    let mut unreadable = profile.0.unreadable_once.lock().unwrap();
                    if unreadable.as_ref() != Some(handle) {
                        return false;
                    }
                    unreadable.take();
                    true
                })
                .unwrap_or(false)
            {
                return Err(Error::CredentialStoreAccessFailed);
            }
            log("resume exact handle");
            Ok(with_profiles(|state, _| {
                state
                    .entries
                    .iter()
                    .find(|(candidate, _)| candidate == handle)
                    .map(|(_, saved)| SavedSession {
                        server: saved.server.clone(),
                        user_id: saved.user_id.clone(),
                        token: saved.token.clone(),
                        login_session: saved.login_session,
                    })
            })
            .flatten())
        }

        fn remember_manual_login(&self, saved: &SavedSession) -> Result<Option<SessionHandle>> {
            if let Ok(remembered) = SHARED_PROFILE.try_with(|profile| {
                let mut state = profile.0.selection.lock().unwrap();
                if state.manual_login.is_some() {
                    state.remember_new_fixture(saved, false)
                } else {
                    Ok(None)
                }
            }) && !matches!(&remembered, Ok(None))
            {
                return remembered;
            }
            if let Some(handle) = PROFILES
                .try_with(|state| {
                    let mut state = state.borrow_mut();
                    let handle = state.uncertain.take()?;
                    state.current_known = false;
                    Some(handle)
                })
                .ok()
                .flatten()
            {
                log("publication uncertain");
                return Err(Error::SessionCommitUncertain { handle });
            }
            log("write denied");
            Ok(None)
        }

        fn begin_session_only(
            &self,
            server: &str,
            user: &str,
            _: Option<&SessionHandle>,
        ) -> Result<Self::Temporary> {
            let scope = (server.into(), user.into());
            if let Ok(result) = SHARED_PROFILE.try_with(|profile| {
                let selection = profile.0.selection.lock().unwrap();
                if let Some((handle, _)) = selection
                    .profiles
                    .entries
                    .iter()
                    .find(|(_, saved)| saved.server == server && saved.user_id == user)
                {
                    return Err(Error::SessionScopeConflict {
                        remembered: Some(handle.clone()),
                    });
                }
                *profile.0.temporary.lock().unwrap() = Some(scope.clone());
                Ok(())
            }) {
                result?;
            }
            Ok(scope)
        }

        fn set_active(&self, handle: &SessionHandle) -> Result<bool> {
            if let Ok(selected) = SHARED_PROFILE.try_with(|profile| {
                let mut state = profile.0.selection.lock().unwrap();
                if !state
                    .profiles
                    .entries
                    .iter()
                    .any(|(candidate, _)| candidate == handle)
                {
                    return false;
                }
                state.select(Some(handle.clone()));
                true
            }) {
                return Ok(selected);
            }
            Ok(PROFILES
                .try_with(|state| {
                    let mut state = state.borrow_mut();
                    if !state
                        .entries
                        .iter()
                        .any(|(candidate, _)| candidate == handle)
                    {
                        return false;
                    }
                    state.active = Some(handle.clone());
                    true
                })
                .unwrap_or(false))
        }

        fn clear_active_if(
            &self,
            _: &Self::Temporary,
            expected: Option<&SessionHandle>,
            revision: u64,
        ) -> Result<bool> {
            if let Ok(cleared) = SHARED_PROFILE.try_with(|profile| {
                let mut state = profile.0.selection.lock().unwrap();
                if state.revision != revision || state.profiles.active.as_ref() != expected {
                    return false;
                }
                state.select(None);
                true
            }) {
                return Ok(cleared);
            }
            Ok(PROFILES
                .try_with(|state| {
                    let mut state = state.borrow_mut();
                    if state.active.as_ref() != expected {
                        return false;
                    }
                    state.active = None;
                    true
                })
                .unwrap_or(expected.is_none()))
        }

        fn open_local_state(
            &self,
            handle: &SessionHandle,
            server: &str,
            user: &str,
        ) -> Result<Option<Self::Store>> {
            if !self
                .load(handle)?
                .is_some_and(|saved| saved.server == server && saved.user_id == user)
            {
                return Ok(None);
            }
            open_account(server, user).map(Some)
        }

        fn open_session_only_local_state(
            &self,
            handle: &Self::Temporary,
            server: &str,
            user: &str,
        ) -> Result<Option<Self::Store>> {
            if handle.0 != server || handle.1 != user {
                return Ok(None);
            }
            open_account(server, user).map(Some)
        }

        fn forget(&self, handle: &SessionHandle) -> Result<SessionRemoval> {
            log("forget exact handle");
            if let Ok(removed) = SHARED_PROFILE.try_with(|profile| {
                let mut state = profile.0.selection.lock().unwrap();
                if !state.profiles.current_known {
                    return Err(Error::CredentialStoreAccessFailed);
                }
                let Some(index) = state
                    .profiles
                    .entries
                    .iter()
                    .position(|(candidate, _)| candidate == handle)
                else {
                    return Ok(SessionRemoval::Stale);
                };
                state.profiles.entries.remove(index);
                if state.profiles.active.as_ref() == Some(handle) {
                    state.select(None);
                }
                Ok(SessionRemoval::Removed)
            }) {
                return removed;
            }
            Ok(PROFILES
                .try_with(|state| {
                    let mut state = state.borrow_mut();
                    let Some(index) = state
                        .entries
                        .iter()
                        .position(|(candidate, _)| candidate == handle)
                    else {
                        return SessionRemoval::Stale;
                    };
                    state.entries.remove(index);
                    if state.active.as_ref() == Some(handle) {
                        state.active = None;
                    }
                    SessionRemoval::Removed
                })
                .unwrap_or(SessionRemoval::Stale))
        }

        fn sign_out(
            &self,
            handle: &SessionHandle,
            server: &str,
            user: &str,
        ) -> Result<SessionRemoval> {
            self.index()?;
            if let Some(mut store) = self.open_local_state(handle, server, user)? {
                store.erase_account()?;
                let removed = self.forget(handle)?;
                if removed == SessionRemoval::Removed {
                    let _ = SHARED_PROFILE.try_with(|profile| {
                        profile
                            .0
                            .selection
                            .lock()
                            .unwrap()
                            .sign_outs
                            .insert(handle.clone());
                    });
                }
                Ok(removed)
            } else {
                Ok(SessionRemoval::Stale)
            }
        }

        fn sign_out_session_only(
            &self,
            handle: &Self::Temporary,
            server: &str,
            user: &str,
        ) -> Result<SessionRemoval> {
            if handle.0 != server || handle.1 != user {
                return Ok(SessionRemoval::Stale);
            }
            if let Ok(mut store) = open_account(server, user) {
                store.erase_account()?;
            }
            let available = DELETION
                .try_with(|state| {
                    if state.available.get() {
                        state.old_entry.set(false);
                        log("deleted old entry");
                        true
                    } else {
                        log("delete denied");
                        false
                    }
                })
                .unwrap_or(PROFILE.try_with(|_| ()).is_ok());
            Ok(if available {
                SessionRemoval::Removed
            } else {
                SessionRemoval::CleanupPending
            })
        }
    }
}

#[tokio::test]
async fn sign_out_retries_failed_credential_cleanup_before_accepting_a_new_login() {
    use credentials::{CALLS, DELETION, Deletion, NEXT_USER, PROFILE};
    use std::cell::Cell;

    let (server, previous) = logout_fixture(true).await;
    let site = previous.server().to_owned();
    let profile = tempfile::tempdir().unwrap();
    let open = |user| LocalState::open_at(profile.path(), &site, user).unwrap();
    let mut old = open(USER);
    old.set_draft(ROOM, None, "old draft").unwrap();
    open(NEXT_USER).set_draft(ROOM, None, "next draft").unwrap();
    let mut controller = Controller {
        session: Some(credentials::temporary(&previous)),
        client: Some(previous.clone()),
        store: Some(old),
        ..Controller::default()
    };
    *controller.slot.lock().unwrap() = Some((previous, 0));
    controller.workspace.select_room(Some(ROOM.into()));
    controller.workspace.posts = vec![tests::history_post("old-post", 1, ROOM)];
    controller.ensure_editors();
    assert_eq!(controller.snapshot().draft.text, "old draft");

    let password_login = || Command::Login {
        server: site.clone(),
        login: "next".into(),
        secret: "next-fixture-password".into(),
    };
    let exercise = async {
        controller.command(Command::SignOut(0));
        let waiting = controller.snapshot();
        assert!(!waiting.signed_in && waiting.posts.is_empty() && waiting.draft.text.is_empty());
        assert!(controller.slot.lock().unwrap().is_none());
        assert!(controller.retirement.is_some());
        assert!(DELETION.with(|state| state.old_entry.get()));

        let (mut logout, _) = timeout(WAIT, server.accept()).await.unwrap().unwrap();
        let (headers, _) = request_with_headers(&mut logout).await;
        assert!(headers.starts_with("POST /chat/api/v4/users/logout "));
        assert!(
            headers
                .to_ascii_lowercase()
                .contains("authorization: bearer login-session")
        );
        json_reply(logout, json!({"status": "OK"})).await;
        finish_logout(&mut controller).await;
        assert_eq!(controller.snapshot().status, "Server confirmed sign-out.");

        controller.command(password_login());
        let blocked = controller.snapshot();
        assert!(!blocked.signed_in && !blocked.busy);
        assert!(blocked.error.contains("cleanup failed"));
        assert!(controller.jobs.is_empty() && controller.retirement.is_some());
        assert!(DELETION.with(|state| state.old_entry.get()));
        assert!(
            timeout(Duration::from_millis(100), server.accept())
                .await
                .is_err()
        );

        DELETION.with(|state| state.available.set(true));
        controller.command(password_login());
        assert!(controller.retirement.is_none());
        assert!(!DELETION.with(|state| state.old_entry.get()));
        let (mut login, _) = timeout(WAIT, server.accept()).await.unwrap().unwrap();
        let (headers, body) = request_with_headers(&mut login).await;
        assert!(headers.starts_with("POST /chat/api/v4/users/login "));
        assert!(!headers.to_ascii_lowercase().contains("authorization:"));
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["login_id"],
            "next"
        );
        let body = json!({"id": NEXT_USER, "username": "next"}).to_string();
        login.write_all(format!(
            "HTTP/1.1 200 OK\r\nConnection: close\r\nToken: new-login-session\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ).as_bytes()).await.unwrap();
        drop(login);
        finish(&mut controller).await;
        let view = controller.snapshot();
        assert!(view.signed_in);
        assert_eq!(view.account, "next");
        assert!(view.posts.is_empty());
        assert!(!view.error.contains("cleanup failed"));
        assert_eq!(
            controller.slot.lock().unwrap().as_ref().unwrap().0.token(),
            "new-login-session"
        );
        controller.workspace.select_room(Some(ROOM.into()));
        controller.ensure_editors();
        assert_eq!(controller.snapshot().draft.text, "next draft");
        assert_eq!(open(USER).draft(ROOM, None), "");
        CALLS.with(|calls| {
            assert_eq!(
                &*calls.borrow(),
                &[
                    "delete denied",
                    "delete denied",
                    "deleted old entry",
                    "write denied"
                ]
            )
        });
    };
    PROFILE
        .scope(
            profile.path().to_owned(),
            CALLS.scope(
                Default::default(),
                DELETION.scope(
                    Deletion {
                        available: Cell::new(false),
                        old_entry: Cell::new(true),
                    },
                    exercise,
                ),
            ),
        )
        .await;
}

#[tokio::test]
async fn denied_resume_then_password_login_restores_both_drafts() {
    use credentials::{CALLS, PROFILE};
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let site = format!("http://{}/chat", server.local_addr().unwrap());
    let root = Some("thread-root");
    let dir = tempfile::tempdir().unwrap();
    let open = |user| LocalState::open_at(dir.path(), &site, user).unwrap();
    let mut previous = open(USER);
    previous.set_draft(ROOM, None, "Черновик канала").unwrap();
    previous.set_draft(ROOM, root, "Thread draft").unwrap();
    open("other")
        .set_draft(ROOM, None, "Other account")
        .unwrap();
    let mut controller = Controller::default();
    let exercise = async {
        controller.command(Command::Resume);
        let denied = controller.snapshot();
        assert!(!denied.signed_in && !denied.busy);
        assert!(denied.error.contains("Couldn’t read the saved session"));
        assert!(denied.error.contains("sign in again"));
        assert!(denied.draft.text.is_empty() && denied.reply_draft.text.is_empty());
        assert!(controller.jobs.is_empty() && controller.store.is_none());
        assert!(controller.retirement.is_none());
        assert_eq!(previous.try_draft(ROOM, None).unwrap(), "Черновик канала");
        assert_eq!(previous.try_draft(ROOM, root).unwrap(), "Thread draft");
        CALLS.with(|calls| assert_eq!(&*calls.borrow(), &["read denied"]));
        assert!(
            timeout(Duration::from_millis(100), server.accept())
                .await
                .is_err()
        );

        controller.command(Command::Login {
            server: site.clone(),
            login: "fixture".into(),
            secret: "synthetic-password".into(),
        });
        let pending = controller.snapshot();
        assert!(pending.busy && !pending.signed_in && pending.error.is_empty());
        let (mut conn, _) = timeout(WAIT, server.accept()).await.unwrap().unwrap();
        let (headers, data) = timeout(WAIT, request_with_headers(&mut conn))
            .await
            .unwrap();
        assert!(headers.starts_with("POST /chat/api/v4/users/login "));
        assert!(!headers.to_ascii_lowercase().contains("authorization:"));
        let body: Value = serde_json::from_str(&data).unwrap();
        assert!(body == json!({"login_id":"fixture","password":"synthetic-password"}));
        CALLS.with(|calls| calls.borrow_mut().push("password login"));
        let body = json!({"id":USER,"username":"fixture"}).to_string();
        conn.write_all(format!("HTTP/1.1 200 OK\r\nConnection: close\r\nToken: synthetic-session\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        drop(conn);
        finish(&mut controller).await;
        CALLS.with(|calls| {
            assert_eq!(
                &*calls.borrow(),
                &["read denied", "password login", "write denied"]
            )
        });
        let signed_in = controller.snapshot();
        assert!(signed_in.signed_in);
        assert_eq!(signed_in.account, "fixture");
        assert!(signed_in.error.contains("The sign-in could not be saved"));
        assert!(!signed_in.error.contains("Couldn’t read"));
        assert!(controller.writer.is_some());

        // Select the original destinations without a live directory or WebSocket.
        controller.workspace.selection.room(Some(ROOM.into()));
        controller
            .workspace
            .selection
            .thread(root.map(str::to_owned));
        controller.ensure_editors();
        let view = controller.snapshot();
        assert_eq!(view.draft.text, "Черновик канала");
        assert_eq!(view.reply_draft.text, "Thread draft");
        assert!(previous.pending_sends().unwrap().is_empty());
    };
    PROFILE
        .scope(
            dir.path().to_owned(),
            CALLS.scope(Default::default(), exercise),
        )
        .await;
    drop(controller);
    assert_eq!(
        open("other").try_draft(ROOM, None).unwrap(),
        "Other account"
    );
    assert_eq!(open(USER).try_draft(ROOM, None).unwrap(), "Черновик канала");
    assert_eq!(open(USER).try_draft(ROOM, root).unwrap(), "Thread draft");
}

#[tokio::test]
async fn multiple_uploads_keep_the_original_thread_and_report_partial_errors() {
    const ROOT: &str = "original-root";
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = format!("http://{}/", server.local_addr().unwrap());
    let fixture = tokio::spawn(async move {
        get_draft_fixture(
            &server,
            "/api/v4/users/me",
            json!({"id": USER, "username": "fixture"}),
        )
        .await;
        for (name, file_id) in [
            ("Résumé one.txt", Some("selectedfirst")),
            ("Too large.txt", None),
            ("second # file.txt", Some("selectedsecond")),
        ] {
            get_draft_fixture(
                &server,
                "/api/v4/posts/original-root/thread",
                json!({"order": [ROOT], "posts": {
                    (ROOT): {"id": ROOT, "channel_id": ROOM, "user_id": USER, "message": "", "create_at": 1}
                }}),
            ).await;
            get_draft_membership(&server).await;
            let (mut conn, _) = server.accept().await.unwrap();
            let (line, bytes) = request(&mut conn).await;
            let target = line
                .strip_prefix("POST ")
                .unwrap()
                .strip_suffix(" HTTP/1.1")
                .unwrap();
            let url = url::Url::parse(&format!("http://fixture{target}")).unwrap();
            assert_eq!(url.path(), "/api/v4/files");
            let query: HashMap<_, _> = url.query_pairs().collect();
            assert_eq!(query["channel_id"], ROOM);
            assert_eq!(query["filename"], name);
            assert_eq!(bytes, name);
            if let Some(id) = file_id {
                json_reply(
                    conn,
                    json!({"file_infos": [{"id": id, "name": name, "size": bytes.len()}]}),
                )
                .await;
            } else {
                conn.write_all(b"HTTP/1.1 413 Content Too Large\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").await.unwrap();
            }
        }
        assert!(
            timeout(Duration::from_millis(100), server.accept())
                .await
                .is_err()
        );
    });
    let temp = tempfile::tempdir().unwrap();
    let open = || LocalState::open_at(temp.path(), &addr, USER).unwrap();
    let mut controller = sending_controller(&addr, open).await;
    controller.workspace.selection.thread(Some(ROOT.into()));
    let paths: Vec<_> = ["Résumé one.txt", "Too large.txt", "second # file.txt"]
        .into_iter()
        .map(|name| {
            let path = temp.path().join(name);
            std::fs::write(&path, name).unwrap();
            path
        })
        .collect();
    let capture = |controller: &Controller| {
        AttachmentScope::capture(&controller.snapshot(), controller.intent, true).unwrap()
    };

    let old_dialog = capture(&controller);
    controller.workspace.selection.thread(Some("other".into()));
    controller.workspace.selection.thread(Some(ROOT.into()));
    controller.command(Command::PickAttachments(old_dialog, paths.clone().into()));
    assert!(controller.jobs.is_empty());

    let old_membership = capture(&controller);
    controller.membership_revision += 1;
    controller.command(Command::PickAttachments(
        old_membership,
        paths.clone().into(),
    ));
    assert!(controller.jobs.is_empty());

    let over_limit: Vec<_> = (0..=MAX_POST_FILES)
        .map(|index| temp.path().join(index.to_string()))
        .collect();
    controller.command(Command::PickAttachments(
        capture(&controller),
        over_limit.into(),
    ));
    assert!(controller.jobs.is_empty());
    assert!(
        controller
            .snapshot()
            .error
            .contains("at most 5 attachments")
    );

    let mut selected = paths.clone();
    selected.insert(1, paths[0].clone());
    controller.command(Command::PickAttachments(
        capture(&controller),
        selected.into(),
    ));
    assert!(controller.snapshot().reply_uploading);
    finish(&mut controller).await;
    let between = controller.snapshot();
    assert!(
        between.reply_uploading,
        "Send must remain gated between uploads"
    );
    assert_eq!(between.reply_files[0].name, "Résumé one.txt");
    let key = between.selection.destination(true).unwrap();
    controller.command(Command::Send(
        between.epoch,
        key.clone(),
        between.reply_draft,
        vec!["selectedfirst".into()],
    ));

    controller
        .workspace
        .select_room(Some("another-room".into()));
    controller
        .workspace
        .selection
        .thread(Some("another-root".into()));
    finish(&mut controller).await; // 413 leaves the following file queued.
    finish(&mut controller).await;
    assert!(controller.jobs.is_empty());
    assert_eq!(
        open().draft_file_ids(ROOM, Some(ROOT)).unwrap(),
        ["selectedfirst", "selectedsecond"]
    );
    assert!(
        open()
            .draft_file_ids("another-room", Some("another-root"))
            .unwrap()
            .is_empty()
    );
    assert!(controller.snapshot().reply_files.is_empty());
    assert!(!controller.snapshot().error.contains("Too large.txt"));

    controller.workspace.select_room(Some(ROOM.into()));
    controller.workspace.selection.thread(Some(ROOT.into()));
    let original = controller.snapshot();
    assert!(!original.reply_uploading);
    assert_eq!(
        original
            .reply_files
            .iter()
            .map(|file| file.name.as_str())
            .collect::<Vec<_>>(),
        ["Résumé one.txt", "second # file.txt"]
    );
    assert!(
        original
            .error
            .contains("Too large.txt: This file exceeds the server’s upload limit.")
    );
    assert!(original.error.contains("Skipped 1 duplicate"));
    timeout(WAIT, fixture).await.unwrap().unwrap();
}

#[tokio::test]
async fn next_upload_rechecks_original_membership_after_switching_teams() {
    const OTHER_TEAM: &str = "team-b";
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = format!("http://{}/", server.local_addr().unwrap());
    let (first_body_received, first_body) = tokio::sync::oneshot::channel();
    let (release_ack, after_revocation) = tokio::sync::oneshot::channel();
    let fixture = tokio::spawn(async move {
        get_draft_fixture(
            &server,
            "/api/v4/users/me",
            json!({"id": USER, "username": "fixture"}),
        )
        .await;
        get_draft_membership(&server).await;
        let (mut first, _) = server.accept().await.unwrap();
        let (line, body) = request(&mut first).await;
        assert_eq!(
            line,
            "POST /api/v4/files?channel_id=test-room&filename=first.txt HTTP/1.1"
        );
        assert_eq!(body, "first.txt");
        first_body_received.send(()).unwrap();

        get_draft_fixture(
            &server,
            "/api/v4/users/me/teams",
            json!([{"id": OTHER_TEAM, "name": OTHER_TEAM, "display_name": "Team B"}]),
        )
        .await;
        let mut paths = Vec::new();
        for _ in 0..2 {
            let (mut conn, _) = server.accept().await.unwrap();
            paths.push(request(&mut conn).await.0);
            json_reply(conn, json!([])).await;
        }
        paths.sort_unstable();
        assert_eq!(
            paths,
            [
                "GET /api/v4/users/me/channels HTTP/1.1",
                "GET /api/v4/users/me/teams/team-b/channels/members HTTP/1.1",
            ]
        );
        get_draft_fixture(
            &server,
            &format!("/api/v4/users/{USER}/teams/{OTHER_TEAM}/channels/categories"),
            json!({"categories": [{
                "user_id": USER, "team_id": OTHER_TEAM, "type": "favorites", "channel_ids": []
            }]}),
        )
        .await;
        after_revocation.await.unwrap();
        json_reply(
            first,
            json!({"file_infos": [{"id": "firstfile", "name": "first.txt"}]}),
        )
        .await;

        let (mut next, _) = server.accept().await.unwrap();
        let (headers, body) = request_with_headers(&mut next).await;
        assert_eq!(
            headers.lines().next().unwrap(),
            format!("GET /api/v4/channels/{ROOM}/members/{USER} HTTP/1.1")
        );
        assert!(
            headers
                .to_ascii_lowercase()
                .contains("cache-control: no-cache, no-store")
        );
        assert!(
            headers
                .to_ascii_lowercase()
                .contains("authorization: bearer synthetic-token")
        );
        assert!(body.is_empty());
        next.write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
        drop(next);
        assert!(
            timeout(Duration::from_millis(150), server.accept())
                .await
                .is_err()
        );
    });
    let temp = tempfile::tempdir().unwrap();
    let open = || LocalState::open_at(temp.path(), &addr, USER).unwrap();
    let mut controller = sending_controller(&addr, open).await;
    controller.workspace.selection.team = "team-a".into();
    controller.workspace.teams.push(Team {
        id: OTHER_TEAM.into(),
        name: "Team B".into(),
    });
    controller.live_online = true;
    controller.live_event(Some(LiveEvent::Disconnected));
    let paths: Vec<_> = ["first.txt", "second.txt"]
        .into_iter()
        .map(|name| {
            let path = temp.path().join(name);
            std::fs::write(&path, name).unwrap();
            path
        })
        .collect();
    let scope = AttachmentScope::capture(&controller.snapshot(), controller.intent, false).unwrap();
    controller.command(Command::PickAttachments(scope, paths.into()));
    timeout(WAIT, first_body).await.unwrap().unwrap();

    controller.navigation.store(1, Ordering::Release);
    controller.command(Command::SelectTeam(controller.epoch, 1, OTHER_TEAM.into()));
    finish(&mut controller).await; // Team B directory contains no membership information for A.
    finish(&mut controller).await; // Team B favorites.
    assert_eq!(controller.workspace.selection.team, OTHER_TEAM);
    assert!(controller.workspace.rooms.is_empty());
    assert!(!controller.denied.contains_key(ROOM));
    assert_eq!(controller.upload_room(), Some(ROOM));
    release_ack.send(()).unwrap();

    finish(&mut controller).await; // First upload ACK.
    finish(&mut controller).await; // Membership denial before the second upload.
    assert!(controller.upload_room().is_none());
    assert_eq!(open().draft_file_ids(ROOM, None).unwrap(), ["firstfile"]);
    let key = Destination {
        room: ROOM.into(),
        root: None,
    };
    assert!(
        controller
            .uploads
            .notice(&key)
            .unwrap()
            .contains("second.txt")
    );
    assert!(controller.snapshot().draft_files.is_empty());
    timeout(WAIT, fixture).await.unwrap().unwrap();
}

#[tokio::test]
async fn multiple_uploads_stop_after_denial_without_requesting_the_next_file() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = format!("http://{}/", server.local_addr().unwrap());
    let fixture = tokio::spawn(async move {
        get_draft_fixture(
            &server,
            "/api/v4/users/me",
            json!({"id": USER, "username": "fixture"}),
        )
        .await;
        get_draft_membership(&server).await;
        let (mut conn, _) = server.accept().await.unwrap();
        let (line, _) = request(&mut conn).await;
        assert!(line.starts_with("POST /api/v4/files?"));
        conn.write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
        drop(conn);
        assert!(
            timeout(Duration::from_millis(100), server.accept())
                .await
                .is_err()
        );
    });
    let temp = tempfile::tempdir().unwrap();
    let open = || LocalState::open_at(temp.path(), &addr, USER).unwrap();
    let mut controller = sending_controller(&addr, open).await;
    let paths: Vec<_> = ["blocked.txt", "not-sent.txt"]
        .into_iter()
        .map(|name| {
            let path = temp.path().join(name);
            std::fs::write(&path, name).unwrap();
            path
        })
        .collect();
    let scope = AttachmentScope::capture(&controller.snapshot(), controller.intent, false).unwrap();
    controller.command(Command::PickAttachments(scope, paths.into()));
    finish(&mut controller).await;
    let snapshot = controller.snapshot();
    assert!(!snapshot.draft_uploading);
    assert!(snapshot.error.contains("blocked.txt"));
    assert!(snapshot.error.contains("Skipped 1 remaining attachment."));
    assert!(open().draft_file_ids(ROOM, None).unwrap().is_empty());
    timeout(WAIT, fixture).await.unwrap().unwrap();
}

#[tokio::test]
async fn pasted_image_uploads_to_the_original_reply_and_oversized_files_stay_local() {
    use crate::media::AttachmentSelection;
    const ROOT: &str = "paste-root";
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = format!("http://{}/", server.local_addr().unwrap());
    let fixture = tokio::spawn(async move {
        get_draft_fixture(
            &server,
            "/api/v4/users/me",
            json!({"id": USER, "username": "fixture"}),
        )
        .await;
        for _ in 0..2 {
            get_draft_fixture(&server, "/api/v4/posts/paste-root/thread", json!({"order": [ROOT], "posts": {
                (ROOT): {"id": ROOT, "channel_id": ROOM, "user_id": USER, "message": "", "create_at": 1}
            }})).await;
            get_draft_membership(&server).await;
        }
        let (mut conn, _) = server.accept().await.unwrap();
        let (line, bytes) = request(&mut conn).await;
        let target = line
            .strip_prefix("POST ")
            .unwrap()
            .strip_suffix(" HTTP/1.1")
            .unwrap();
        let url = url::Url::parse(&format!("http://fixture{target}")).unwrap();
        assert_eq!(url.path(), "/api/v4/files");
        let query: HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(query["channel_id"], ROOM);
        assert_eq!(query["filename"], "Pasted image.png");
        assert_eq!(bytes, "synthetic encoded payload");
        json_reply(
            conn,
            json!({"file_infos": [{"id": "clipboardfile", "name": "Pasted image.png"}]}),
        )
        .await;
    });
    let directory = tempfile::tempdir().unwrap();
    let open = || LocalState::open_at(directory.path(), &addr, USER).unwrap();
    let mut controller = sending_controller(&addr, open).await;
    controller.workspace.selection.thread(Some(ROOT.into()));
    let scope = |controller: &Controller| {
        AttachmentScope::capture(&controller.snapshot(), controller.intent, true).unwrap()
    };
    let oversized = directory.path().join("oversized.txt");
    std::fs::File::create(&oversized)
        .unwrap()
        .set_len(mm_client::MAX_PASTED_ATTACHMENT_BYTES as u64 + 1)
        .unwrap();
    controller.command(Command::PickAttachments(
        scope(&controller),
        AttachmentSelection::Files {
            paths: vec![oversized],
            pasted: true,
        },
    ));
    finish(&mut controller).await;
    assert!(controller.snapshot().error.contains("20 MiB"));
    assert!(open().draft_file_ids(ROOM, Some(ROOT)).unwrap().is_empty());

    controller.command(Command::PickAttachments(
        scope(&controller),
        AttachmentSelection::Image {
            name: "Pasted image.png",
            bytes: b"synthetic encoded payload".to_vec(),
        },
    ));
    assert!(controller.snapshot().reply_uploading);
    finish(&mut controller).await;
    let view = controller.snapshot();
    assert_eq!(view.reply_files[0].name, "Pasted image.png");
    assert!(view.draft_files.is_empty());
    assert!(!view.reply_uploading);
    assert_eq!(
        open().draft_file_ids(ROOM, Some(ROOT)).unwrap(),
        ["clipboardfile"]
    );
    timeout(WAIT, fixture).await.unwrap().unwrap();
}

#[tokio::test]
async fn confirmed_team_loss_retires_visible_content_before_fallback_rooms_complete() {
    use crate::{
        PostActions, PostLinks, PostRow, Postroom, RoomRow, Ui, filter_rooms, render, rich_body,
    };
    use slint::{ComponentHandle, Model, ModelRc, VecModel};

    async fn get(server: &TcpListener) -> (TcpStream, String) {
        let (mut conn, _) = timeout(WAIT, server.accept()).await.unwrap().unwrap();
        let (line, _) = request(&mut conn).await;
        (conn, line.split_whitespace().nth(1).unwrap().to_owned())
    }
    async fn forbidden(mut conn: TcpStream) {
        conn.write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
    }
    async fn teams(server: &TcpListener) {
        let (conn, path) = get(server).await;
        assert_eq!(path, "/chat/api/v4/users/me/teams");
        json_reply(
            conn,
            json!([{"id":"beta","display_name":"Second","name":"beta"}]),
        )
        .await;
    }
    async fn fallback(server: &TcpListener) -> TcpStream {
        let mut channel = None;
        for _ in 0..2 {
            let (conn, path) = get(server).await;
            match path.as_str() {
                "/chat/api/v4/users/me/channels" => channel = Some(conn),
                "/chat/api/v4/users/me/teams/beta/channels/members" => {
                    json_reply(conn, json!([])).await
                }
                _ => panic!("unexpected GET {path}"),
            }
        }
        channel.unwrap()
    }
    i_slint_backend_testing::init_no_event_loop();
    let (server, client) = logout_fixture(false).await;
    let mut controller = Controller::default();
    controller.install_directory(tests::directory_fixture("alpha", &[ROOM]));
    controller.client = Some(client);
    controller.workspace.posts = vec![tests::history_post("private", 1, ROOM)];
    let ui = Postroom::new().unwrap();
    rich_body::wire(&ui);
    ui.set_rooms(ModelRc::new(VecModel::<RoomRow>::default()));
    ui.on_filter_rooms(filter_rooms);
    ui.set_posts(ModelRc::new(VecModel::<PostRow>::default()));
    let state = Ui::default();
    let show = |ctrl: &Controller| {
        render(
            &ui,
            &state,
            &ctrl.navigation,
            &ctrl.visibility,
            Arc::new(ctrl.snapshot()),
        )
    };
    show(&controller);
    let row = ui.get_posts().row_data(0).unwrap();
    let copy = || {
        ui.global::<PostLinks>().invoke_copy_message_text(
            row.id.clone(),
            ui.global::<PostActions>().get_access_revision(),
            row.formatted.clone(),
        )
    };
    assert!(copy());
    controller.navigation.store(1, Ordering::Release);
    controller.open_original(1, "target".into(), false);
    let (original, path) = get(&server).await;
    assert_eq!(path, "/chat/api/v4/posts/target");
    controller.live_event(Some(LiveEvent::MembershipChanged(None)));
    controller.refresh_directory();
    teams(&server).await;
    // Neither the pending original nor the fallback channels has replied.
    // The successful teams response must be independently publishable.
    let removal = timeout(WAIT, controller.jobs.join_next())
        .await
        .expect("team loss blocked on fallback rooms")
        .unwrap()
        .unwrap();
    controller.complete(removal);
    show(&controller);
    let held = fallback(&server).await;
    assert!(ui.get_selected_room().is_empty());
    assert!(ui.get_teams().iter().all(|item| item.id != "alpha"));
    assert_eq!(ui.get_posts().row_count(), 0);
    assert!(!copy());
    forbidden(held).await;
    finish(&mut controller).await;
    show(&controller);
    assert!(!copy());
    assert!(controller.workspace.rooms.is_empty());
    forbidden(original).await;
    finish(&mut controller).await;
    assert_eq!(controller.intent, 1);
    controller.refresh_directory();
    teams(&server).await;
    json_reply(
        fallback(&server).await,
        json!([{"id":"new","team_id":"beta","type":"O","name":"new","display_name":"Current"}]),
    )
    .await;
    finish(&mut controller).await;
    show(&controller);
    assert_eq!(ui.get_selected_team(), "beta");
    assert_eq!(ui.get_selected_room(), "new");
    assert_eq!(ui.get_rooms().row_count(), 1);
    assert!(!copy());
}

#[tokio::test]
async fn team_loss_cancels_queued_files_only_for_the_missing_team_and_current_request() {
    let (server, client) = logout_fixture(false).await;
    let temp = tempfile::tempdir().unwrap();
    let mut controller = Controller::default();
    controller.install_directory(tests::directory_fixture("alpha", &[ROOM]));
    controller.store = Some(LocalState::open_at(temp.path(), client.server(), USER).unwrap());
    controller.client = Some(client);
    let paths: Vec<_> = ["first", "second"]
        .into_iter()
        .map(|name| {
            let path = temp.path().join(name);
            std::fs::write(&path, name).unwrap();
            path
        })
        .collect();
    let scope = AttachmentScope::capture(&controller.snapshot(), 0, false).unwrap();
    controller.command(Command::PickAttachments(scope, paths.into()));
    assert_eq!(controller.upload_room(), Some(ROOM));
    let (mut check, _) = timeout(WAIT, server.accept()).await.unwrap().unwrap();
    assert!(
        request(&mut check)
            .await
            .0
            .starts_with("GET /chat/api/v4/channels/test-room/members/")
    );
    let loss = |epoch, request, remaining: &str| {
        Job::TeamsRemoved(
            epoch,
            request,
            vec![Team {
                id: remaining.into(),
                name: remaining.into(),
            }],
            remaining.into(),
        )
    };
    controller.directory_id = 5;
    controller.complete(loss(1, 5, "beta"));
    controller.complete(loss(0, 4, "beta"));
    assert_eq!(controller.workspace.teams.len(), 2);
    assert_eq!(controller.upload_room(), Some(ROOM));
    controller.complete(loss(0, 5, "alpha"));
    assert_eq!(controller.upload_room(), Some(ROOM));
    controller.invalidate_directory();
    controller.complete(loss(0, controller.directory_id, "beta"));
    assert_eq!(controller.upload_room(), None);
    assert!(controller.workspace.selection.room.is_none());
    // The first file's membership read is still unanswered. Nothing has
    // been posted, and no later callback may advance the queue.
    controller.invalidate_directory();
    drop(check);
}

#[tokio::test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for the rendered return action"]
async fn search_return_waits_for_the_original_route_to_settle() {
    use crate::{PostActions, PostRow, Postroom, RoomRow, Ui, open_action_result, render};
    use i_slint_backend_testing::{ElementHandle, mock_elapsed_time};
    use slint::{ComponentHandle, ModelRc, VecModel};
    use std::{cell::Cell, rc::Rc};

    i_slint_backend_testing::init_no_event_loop();
    for available in [false, true] {
        let (server, client) = logout_fixture(false).await;
        let mut controller = Controller::default();
        controller.install_directory(tests::directory_fixture("alpha", &[ROOM, "other"]));
        controller.client = Some(client);
        let ui = Postroom::new().unwrap();
        ui.set_rooms(ModelRc::new(VecModel::<RoomRow>::default()));
        ui.on_filter_rooms(crate::filter_rooms);
        ui.set_posts(ModelRc::new(VecModel::<PostRow>::default()));
        ui.show().unwrap();
        let state = Ui::default();
        let (send, mut commands) = mpsc::unbounded_channel();
        let show = |ctrl: &Controller| {
            render(
                &ui,
                &state,
                &ctrl.navigation,
                &ctrl.visibility,
                Arc::new(ctrl.snapshot()),
            );
            mock_elapsed_time(Duration::from_millis(32));
        };
        show(&controller);
        let panel = ui.global::<PostActions>();
        let returns = Rc::new(Cell::new(0));
        let count = returns.clone();
        panel.on_return_to_results(move || count.set(count.get() + 1));
        // park_search has hidden the result list before dispatching OpenOriginal.
        panel.set_can_return_to_results(true);
        open_action_result(&ui, &state, &send, &controller.navigation, "target".into());
        controller.command(commands.try_recv().unwrap());
        let (mut held, _) = timeout(WAIT, server.accept()).await.unwrap().unwrap();
        assert!(
            request(&mut held)
                .await
                .0
                .starts_with("GET /chat/api/v4/posts/target ")
        );
        show(&controller); // An unrelated snapshot while GET is still pending.
        assert_eq!(ui.get_selected_room(), ROOM);
        let button = |label| ElementHandle::find_by_accessible_label(&ui, label).next();
        if let Some(back) = button("Back to search results") {
            back.invoke_accessible_default_action();
        }
        assert_eq!(returns.get(), 0, "an unfinished jump still owns navigation");
        let waiting = button("Opening message…").unwrap();
        assert_eq!(waiting.accessible_enabled(), Some(false));
        waiting.invoke_accessible_default_action();
        assert_eq!(returns.get(), 0);
        if available {
            // Supply the authorized response at the controller boundary, after
            // proving that the real HTTP job for this ID is still in flight.
            controller.open_job.take().unwrap().abort();
            let post = tests::history_post("target", 5, "other");
            let result = OpenOriginal {
                team_id: "alpha".into(),
                timeline: vec![post.clone()],
                post,
                thread: Vec::new(),
            };
            controller.complete(Job::Original(
                OriginalRequest {
                    epoch: 0,
                    foreground_generation: controller.receipt_generation,
                    membership: controller.membership_revision,
                    intent: 1,
                    id: "target".into(),
                    include_thread: false,
                    retried: false,
                },
                Ok(Box::new((
                    tests::directory_fixture("alpha", &[ROOM, "other"]),
                    result,
                ))),
            ));
        } else {
            held.write_all(
                b"HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            )
            .await
            .unwrap();
            finish(&mut controller).await;
        }
        assert_eq!(controller.intent, 1);
        show(&controller);
        assert_eq!(
            ui.get_selected_room(),
            if available { "other" } else { ROOM }
        );
        let ready = button("Back to search results").unwrap();
        assert_eq!(ready.accessible_enabled(), Some(true));
        ready.invoke_accessible_default_action();
        assert_eq!(returns.get(), 1);
    }
}

#[tokio::test]
async fn clicking_a_visible_room_reselects_its_team_while_a_notification_is_loading() {
    use crate::{Postroom, RoomRow, TeamRow, Ui, render};
    use slint::{ModelRc, VecModel};

    i_slint_backend_testing::init_no_event_loop();
    for available in [true, false] {
        let (server, client) = logout_fixture(false).await;
        let mut controller = Controller::default();
        controller.install_directory(tests::directory_fixture("alpha", &[ROOM, "neighbor"]));
        controller.client = Some(client);
        let ui = Postroom::new().unwrap();
        ui.set_teams(ModelRc::new(VecModel::<TeamRow>::default()));
        ui.set_rooms(ModelRc::new(VecModel::<RoomRow>::default()));
        ui.on_filter_rooms(crate::filter_rooms);
        let state = Ui::default();
        let (send, mut commands) = mpsc::unbounded_channel();
        crate::wire_callbacks(
            &ui,
            &state,
            &send,
            &controller.navigation,
            &controller.visibility,
        );
        let show = |ctrl: &Controller| {
            render(
                &ui,
                &state,
                &ctrl.navigation,
                &ctrl.visibility,
                Arc::new(ctrl.snapshot()),
            )
        };
        show(&controller);
        assert_eq!(ui.get_selected_team(), "alpha");

        controller.navigation.store(1, Ordering::Release);
        controller.command(Command::SelectTeam(0, 1, "beta".into()));
        let beta_id = controller.directory_id;
        controller.navigation.store(2, Ordering::Release);
        controller.command(Command::OpenOriginal(0, 2, "target".into(), false));
        let mut held = Vec::new();
        for _ in 0..2 {
            let (mut conn, _) = timeout(WAIT, server.accept()).await.unwrap().unwrap();
            let (line, _) = request(&mut conn).await;
            held.push((line, conn));
        }
        assert!(
            held.iter()
                .any(|(line, _)| line.starts_with("GET /chat/api/v4/posts/target "))
        );
        show(&controller);
        assert_eq!(controller.workspace.selection.team, "beta");
        assert_eq!(ui.get_selected_team(), "alpha");
        ui.invoke_select_room("neighbor".into());
        controller.command(commands.try_recv().unwrap());
        assert_eq!(controller.intent, 3);
        assert_eq!(controller.workspace.selection.team, "alpha");
        assert!(controller.workspace.selection.room.is_none());
        // Neither the canceled route nor a completed old directory may win.
        controller.complete(Job::Original(
            OriginalRequest {
                epoch: 0,
                foreground_generation: controller.receipt_generation,
                membership: controller.membership_revision,
                intent: 2,
                id: "target".into(),
                include_thread: false,
                retried: false,
            },
            Err(Error::InvalidInput("late")),
        ));
        controller.complete(Job::Directory(
            0,
            beta_id,
            Ok(tests::directory_fixture("beta", &["other"])),
        ));
        let (mut conn, _) = timeout(WAIT, server.accept()).await.unwrap().unwrap();
        assert!(
            request(&mut conn)
                .await
                .0
                .starts_with("GET /chat/api/v4/users/me/teams ")
        );
        json_reply(conn,json!([{"id":"alpha","name":"alpha","display_name":"First"},{"id":"beta","name":"beta","display_name":"Second"}])).await;
        for _ in 0..2 {
            let (mut conn, _) = timeout(WAIT, server.accept()).await.unwrap().unwrap();
            let line = request(&mut conn).await.0;
            if line.starts_with("GET /chat/api/v4/users/me/teams/alpha/channels/members ") {
                json_reply(conn, json!([])).await;
            } else {
                assert!(
                    line.starts_with("GET /chat/api/v4/users/me/channels "),
                    "{line}"
                );
                let mut rooms = vec![
                    json!({"id":ROOM,"team_id":"alpha","type":"O","name":"first","display_name":"First"}),
                ];
                if available {
                    rooms.push(json!({"id":"neighbor","team_id":"alpha","type":"P","name":"neighbor","display_name":"Neighbor"}));
                }
                json_reply(conn, json!(rooms)).await;
            }
        }
        loop {
            match timeout(WAIT, controller.jobs.join_next())
                .await
                .unwrap()
                .unwrap()
            {
                Ok(job) => {
                    controller.complete(job);
                    break;
                }
                Err(e) => assert!(e.is_cancelled()),
            }
        }
        show(&controller);
        assert_eq!(ui.get_selected_team(), "alpha");
        assert_eq!(
            ui.get_selected_room(),
            if available { "neighbor" } else { "" }
        );
        assert_eq!(
            controller.workspace.selection.room.as_deref(),
            available.then_some("neighbor")
        );
        assert!(controller.mark_read.is_none());
        if !available {
            // A periodic refresh must not silently open and mark a neighboring room.
            controller.install_directory(tests::directory_fixture("alpha", &[ROOM]));
            show(&controller);
            assert!(ui.get_selected_room().is_empty());
            assert!(controller.view_job.is_none());
            assert!(controller.mark_read.is_none());
            assert_eq!(
                controller.error,
                "This conversation is no longer available."
            );
            controller.install_directory(tests::directory_fixture("alpha", &[ROOM, "neighbor"]));
            show(&controller);
            assert!(ui.get_selected_room().is_empty());
            ui.invoke_select_room(ROOM.into());
            controller.command(commands.try_recv().unwrap());
            show(&controller);
            assert_eq!(ui.get_selected_room(), ROOM);
            assert!(controller.error.is_empty());
        }
    }
}

#[tokio::test]
async fn expiry_retains_held_writes_and_blocks_reauthentication_until_they_are_saved() {
    use std::fs;

    let profile = tempfile::tempdir().unwrap();
    let server = "http://127.0.0.1:9/chat";
    let open = || LocalState::open_at(profile.path(), server, USER).unwrap();
    let mut store = open();
    store.set_draft(ROOM, None, "A1 prior draft").unwrap();
    let pending = PendingSend {
        pending_id: "held-ack".into(),
        channel_id: ROOM.into(),
        root_id: None,
        body: "A1 prior draft".into(),
        file_ids: vec![],
    };
    store.record_send(&pending).unwrap();
    let writer = DraftWriter::start(open(), || {}).unwrap();
    let pause = writer.pause();
    let key = Destination {
        room: ROOM.into(),
        root: None,
    };
    assert!(writer.edit(
        key,
        Draft {
            text: "A1 last queued draft".into(),
            edit: 1
        }
    ));

    let lock = profile.path().join("drafts-v1/.updates.lock");
    fs::remove_file(&lock).unwrap();
    fs::create_dir(&lock).unwrap();

    let mut controller = Controller {
        store: Some(store),
        writer: Some(writer),
        ..Controller::default()
    };
    let unwritten = Destination {
        room: "second-room".into(),
        root: None,
    };
    controller
        .unwritten_edits
        .insert(unwritten.clone(), String::new());
    controller.workspace.drafts.edit(
        &unwritten,
        Draft {
            text: "A1 last unwritten draft".into(),
            edit: 1,
        },
    );
    let old_epoch = controller.epoch;
    controller.expired();
    assert_ne!(controller.epoch, old_epoch);
    assert!(!controller.snapshot().signed_in);
    assert!(!controller.drafts_ready_for_exit());
    controller.command(Command::Edit(
        old_epoch,
        Destination {
            room: ROOM.into(),
            root: None,
        },
        Draft {
            text: "late callback".into(),
            edit: 2,
        },
    ));
    controller.command(Command::Resume);
    assert!(
        controller.jobs.is_empty(),
        "resume must wait for the retired writer"
    );
    controller.command(Command::Login {
        server: server.into(),
        login: "other".into(),
        secret: "fixture".into(),
    });
    assert!(
        controller.jobs.is_empty(),
        "login must wait for the retired writer"
    );

    pause.send(()).unwrap();
    // Complete a barrier while I/O is still denied, then let retries use the
    // same retained writer after storage becomes available.
    let writer = controller
        .expired_draft_writes
        .as_ref()
        .unwrap()
        .writer
        .as_ref()
        .unwrap();
    assert!(!writer.fence());
    fs::remove_dir(&lock).unwrap();
    assert!(
        writer.fence(),
        "the same writer must save after storage recovers"
    );
    assert!((0..4).any(|_| controller.drafts_ready_for_exit()));
    let saved = open();
    assert_eq!(saved.try_draft(ROOM, None).unwrap(), "A1 last queued draft");
    assert_eq!(
        saved.try_draft("second-room", None).unwrap(),
        "A1 last unwritten draft"
    );
    assert_eq!(saved.pending_sends().unwrap(), [pending]);
}

fn session_handle(account: u8, generation: u8) -> SessionHandle {
    serde_json::from_value(json!({
        "account": format!("{account:064x}"),
        "generation": format!("{generation:064x}"),
    }))
    .unwrap()
}

#[tokio::test]
async fn managed_account_start_defers_network_until_activation() {
    let (listener, client) = logout_fixture(false).await;
    let profile = tempfile::tempdir().unwrap();
    let server = client.server().to_owned();
    let open = || LocalState::open_at(profile.path(), &server, USER).unwrap();
    let pending = PendingSend {
        pending_id: "preserved-at-startup".into(),
        channel_id: ROOM.into(),
        root_id: None,
        body: "already attempted".into(),
        file_ids: vec![],
    };
    open().record_send(&pending).unwrap();

    credentials::PROFILE
        .scope(profile.path().to_owned(), async {
            let binding = credentials::temporary(&client);
            let sessions = open_sessions().unwrap();
            let mut controller = Controller {
                foreground: false,
                managed_runtime: true,
                ..Controller::default()
            };
            controller.install_authenticated(&sessions, client, binding, false);
            assert!(controller.client.is_some() && controller.writer.is_some());
            assert_eq!(controller.workspace.drafts.attempts.len(), 1);
            assert!(
                !controller
                    .workspace
                    .drafts
                    .attempts
                    .values()
                    .next()
                    .unwrap()
                    .checking
            );
            assert!(controller.live.is_none());
            assert!(controller.directory_job.is_none());
            assert!(
                controller.jobs.is_empty(),
                "Ready must not race a startup 401"
            );

            controller.foreground = true;
            controller.refresh_directory();
            let (mut response, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
            assert!(
                request(&mut response)
                    .await
                    .0
                    .starts_with("GET /chat/api/v4/users/me/teams ")
            );
            response
                .write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                )
                .await
                .unwrap();
            drop(response);
            finish(&mut controller).await;
            assert!(controller.client.is_none());
            assert_eq!(open().pending_sends().unwrap(), [pending]);
        })
        .await;
}

#[tokio::test]
async fn expiry_holds_erased_writer_input_outside_the_next_account() {
    use credentials::{PROFILE, PROFILES, SavedProfiles};
    use std::{cell::RefCell, fs};

    let (listener, client) = logout_fixture(true).await;
    let server = client.server().to_owned();
    let profile = tempfile::tempdir().unwrap();
    let open = |user| LocalState::open_at(profile.path(), &server, user).unwrap();
    let mut store = open(USER);
    store.set_draft(ROOM, None, "A on disk").unwrap();
    let pending = PendingSend {
        pending_id: "A-pending".into(),
        channel_id: ROOM.into(),
        root_id: None,
        body: "A on disk".into(),
        file_ids: vec![],
    };
    store.record_send(&pending).unwrap();
    let marker = fs::read_dir(profile.path().join("drafts-v1"))
        .unwrap()
        .map(|entry| entry.unwrap().path().join(".generation"))
        .find(|path| path.is_file())
        .unwrap();
    let generation = "b".repeat(64);
    let old = session_handle(1, 1);
    let replacement = session_handle(1, 2);
    let replacement_session = credentials::verified(&client);
    open("neighbor").set_draft(ROOM, None, "B on disk").unwrap();
    let state = SavedProfiles {
        active: Some(old.clone()),
        entries: vec![(old, credentials::verified(&client))],
        current_known: true,
        uncertain: None,
    };

    PROFILE.scope(profile.path().to_owned(), PROFILES.scope(RefCell::new(state), async {
        let sessions = open_sessions().unwrap();
        let resume = sessions.prepare_resume().unwrap().unwrap();
        let binding = sessions.finish_resume(resume, &server, USER).unwrap().unwrap();
        let writer = DraftWriter::start(open(USER), || {}).unwrap();
        let mut controller = Controller {
            client: Some(client),
            session: Some(binding),
            store: Some(store),
            writer: Some(writer),
            ..Controller::default()
        };
        let pause = controller.writer.as_ref().unwrap().pause();
        let old_epoch = controller.epoch;
        let room = Destination { room: ROOM.into(), root: None };
        let reply = Destination { room: ROOM.into(), root: Some("root".into()) };
        let queued = Draft { text: "A queued latest".into(), edit: 8 };
        let unwritten = Draft { text: "A unwritten reply".into(), edit: 9 };
        for draft in [Draft { text: "A queued earlier".into(), edit: 7 }, queued.clone()] {
            controller.workspace.drafts.edit(&room, draft);
            controller.persist_draft(&room);
        }
        assert!(!controller.unwritten_edits.contains_key(&room));
        controller.workspace.drafts.edit(&reply, unwritten.clone());
        controller.unwritten_edits.insert(reply.clone(), String::new());

        controller.refresh_directory();
        let (mut response, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
        assert!(request(&mut response).await.0.starts_with("GET /chat/api/v4/users/me/teams "));
        // A second process owns A's existing data before the original request fails.
        fs::write(&marker, &generation).unwrap();
        PROFILES.with(|state| {
            let mut state = state.borrow_mut();
            state.entries[0] = (replacement.clone(), replacement_session);
            state.active = Some(replacement.clone());
        });
        response.write_all(b"HTTP/1.1 401 Unauthorized\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").await.unwrap();
        drop(response);
        finish(&mut controller).await;
        assert!(!controller.snapshot().signed_in);
        assert!(!controller.ready_for_authentication(), "a held writer is not erased evidence");
        assert!(controller.retained_draft_inputs.is_empty());

        pause.send(()).unwrap();
        let writer = controller.expired_draft_writes.as_ref().unwrap().writer.as_ref().unwrap();
        assert!(!writer.fence());
        controller.command(Command::Login {
            server: server.clone(),
            login: "neighbor".into(),
            secret: "synthetic-password".into(),
        });
        let (mut response, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
        assert!(request(&mut response).await.0.starts_with("POST /chat/api/v4/users/login "));
        let body = json!({"id":"neighbor","username":"neighbor"}).to_string();
        response.write_all(format!(
            "HTTP/1.1 200 OK\r\nConnection: close\r\nToken: neighbor-login\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len(),
        ).as_bytes()).await.unwrap();
        drop(response);
        finish(&mut controller).await;
        assert_eq!(controller.client.as_ref().unwrap().me().id, "neighbor");
        assert!(controller.expired_draft_writes.is_none());
        controller.workspace.selection.room(Some(ROOM.into()));
        controller.view_ready = Some(controller.workspace.selection.clone());
        controller.ensure_editors();
        controller.command(Command::Edit(old_epoch, room.clone(), Draft {
            text: "late callback".into(),
            edit: 10,
        }));
        assert_eq!(controller.snapshot().draft.text, "B on disk");
        assert_eq!(controller.snapshot().retained_drafts, retained_drafts::Panel::default());
        assert!(controller.workspace.drafts.attempts.is_empty());
        assert!(!controller.drafts_ready_for_exit());

        let retained = controller.retained_draft_inputs.first().unwrap();
        assert_eq!(retained.epoch, old_epoch);
        assert_eq!(retained.edits, HashMap::from([(room, queued), (reply, unwritten)]));
        assert!(sessions.open_local_state(&retained.binding).unwrap().is_none());
        PROFILES.with(|state| assert_eq!(state.borrow().entries[0].0, replacement));
        let current_a = open(USER);
        assert_eq!(current_a.try_draft(ROOM, None).unwrap(), "A on disk");
        assert_eq!(current_a.try_draft(ROOM, Some("root")).unwrap(), "");
        assert_eq!(current_a.pending_sends().unwrap(), [pending]);
        assert_eq!(open("neighbor").try_draft(ROOM, None).unwrap(), "B on disk");
        assert_eq!(fs::read_to_string(marker).unwrap(), generation);
    })).await;
}

#[tokio::test]
async fn sequential_expiries_preserve_each_account_and_generation() {
    use retained_drafts::{Action, Content, Panel};
    use session_binding::Catalog;
    use std::fs;

    let (listener, a) = logout_fixture(false).await;
    let server = a.server();
    let (b, ()) = tokio::join!(
        Client::resume(server, "neighbor-token"),
        get_draft_fixture(
            &listener,
            "/chat/api/v4/users/me",
            json!({"id":"neighbor","username":"neighbor"}),
        ),
    );
    let b = b.unwrap();
    let profile = tempfile::tempdir().unwrap();
    let open = |user: &str| LocalState::open_at(profile.path(), server, user).unwrap();
    let markers = || {
        fs::read_dir(profile.path().join("drafts-v1"))
            .unwrap()
            .map(|entry| entry.unwrap().path().join(".generation"))
            .filter(|path| path.is_file())
            .collect::<Vec<_>>()
    };
    open(USER).set_draft(ROOM, None, "A on disk").unwrap();
    let a_marker = markers().pop().unwrap();
    open("neighbor").set_draft(ROOM, None, "B on disk").unwrap();
    let b_marker = markers()
        .into_iter()
        .find(|path| path != &a_marker)
        .unwrap();
    let room = Destination {
        room: ROOM.into(),
        root: None,
    };

    let remembered = credentials::SharedProfile::new(Vec::new());
    remembered.scope(async {
    // Install a verified login through the authentication gate without starting
    // the live feed. The loopback server handles directory and membership requests.
    let generation = std::cell::Cell::new(0);
    let enter = |controller: &mut Controller, client: &Client, manual| {
        assert!(
            controller.ready_for_authentication(),
            "retained edits cannot block sign-in"
        );
        controller.reset();
        generation.set(generation.get() + 1);
        let account = if client.me().id == USER { 1 } else { 2 };
        let handle = session_handle(account, generation.get());
        let index = credentials::FakeCatalog.index().unwrap();
        if let Some(previous) = index.profiles.iter().find(|previous| previous.account_key() == handle.account_key()) {
            assert_eq!(credentials::FakeCatalog.forget(previous).unwrap(), SessionRemoval::Removed);
        }
        remembered.remember_after_expiry(handle.clone(), credentials::verified(client));
        let binding = runtime::fixture_remembered_binding(client, &handle);
        controller.store = Some(open(&client.me().id));
        controller.writer = Some(DraftWriter::start(open(&client.me().id), || {}).unwrap());
        controller.writer_continuity = runtime::RetainedContinuity::capture(&binding);
        controller.session = Some(binding);
        controller.client = Some(client.clone());
        controller.retained_review.manual_sign_in = manual;
        controller.workspace.selection.team = "team".into();
        controller.workspace.selection.room(Some(ROOM.into()));
        controller.view_ready = Some(controller.workspace.selection.clone());
        controller.ensure_editors();
    };

    let mut controller = Controller::default();
    for (generation, client, marker, text) in [
        (1, &a, &a_marker, "A first"),
        (2, &b, &b_marker, "B first"),
        (3, &a, &a_marker, "A second"),
    ] {
        enter(&mut controller, client, true);
        if generation == 2 {
            assert_eq!(controller.snapshot().retained_drafts, Panel::default());
        }
        let pause = controller.writer.as_ref().unwrap().pause();
        controller.workspace.drafts.edit(
            &room,
            Draft {
                text: text.into(),
                edit: 1,
            },
        );
        controller.persist_draft(&room);
        controller.refresh_directory();
        let (mut response, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
        assert!(
            request(&mut response)
                .await
                .0
                .starts_with("GET /chat/api/v4/users/me/teams ")
        );
        fs::write(marker, format!("{generation:064x}")).unwrap();
        response
            .write_all(
                b"HTTP/1.1 401 Unauthorized\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            )
            .await
            .unwrap();
        drop(response);
        finish(&mut controller).await;
        assert_eq!(controller.snapshot().retained_drafts, Panel::default());
        pause.send(()).unwrap();
        let writer = controller
            .expired_draft_writes
            .as_ref()
            .unwrap()
            .writer
            .as_ref()
            .unwrap();
        assert!(!writer.fence());
        assert!(
            controller.ready_for_authentication(),
            "each erased generation must retire"
        );
        assert!(!controller.drafts_ready_for_exit());
    }

    assert_eq!(controller.retained_draft_inputs.len(), 3);
    enter(&mut controller, &a, false);
    assert_eq!(controller.snapshot().retained_drafts, Panel::default());
    enter(&mut controller, &a, true);
    let mut previous_ticket = None;
    for (client, expected) in [(&a, "A second"), (&a, "A first"), (&b, "B first")] {
        if controller.client.as_ref().unwrap().me().id != client.me().id {
            enter(&mut controller, client, true);
            previous_ticket = None;
        }
        assert!(controller.snapshot().retained_drafts.channel);
        let (epoch, intent) = (controller.epoch, controller.intent);
        controller.command(Command::RetainedDraft(
            epoch,
            intent,
            Action::Review(room.clone()),
        ));
        assert_eq!(
            controller
                .snapshot()
                .retained_drafts
                .review
                .unwrap()
                .content,
            Content::Checking,
        );
        timeout(WAIT, async {
            get_draft_fixture(
                &listener,
                &format!("/chat/api/v4/channels/{ROOM}"),
                json!({"id":ROOM,"team_id":"team","type":"P","name":"private","display_name":"Private"}),
            ).await;
            get_draft_fixture(
                &listener,
                &format!("/chat/api/v4/channels/{ROOM}/members/{}", client.me().id),
                json!({"channel_id": ROOM, "user_id": client.me().id}),
            ).await;
        }).await.unwrap();
        finish(&mut controller).await;
        if let Some(ticket) = previous_ticket {
            controller.command(Command::RetainedDraft(
                epoch,
                intent,
                Action::Discard(ticket),
            ));
        }
        let review = controller.snapshot().retained_drafts.review.unwrap();
        let Content::Ready(ticket) = review.content else { panic!("expected a preview ticket") };
        let (reply, mut text) = tokio::sync::oneshot::channel();
        controller.command(Command::RetainedDraft(epoch, intent, Action::ConsumeText(retained_drafts::TextUse::Preview, ticket, reply)));
        assert_eq!(text.try_recv().unwrap().unwrap().1, expected);
        assert!(!controller.drafts_ready_for_exit());
        controller.command(Command::RetainedDraft(
            epoch,
            intent,
            Action::Discard(review.ticket),
        ));
        previous_ticket = Some(review.ticket);
    }
    assert!(controller.drafts_ready_for_exit());
    assert_eq!(open(USER).try_draft(ROOM, None).unwrap(), "A on disk");
    assert_eq!(open("neighbor").try_draft(ROOM, None).unwrap(), "B on disk");
    }).await;
}

#[tokio::test]
async fn expiry_hands_off_the_last_rendered_edit_before_clearing_pending() {
    use crate::{Postroom, Ui, render, wire_callbacks};

    i_slint_backend_testing::init_no_event_loop();
    for (stop_before_expiry, already_accepted) in [(false, false), (true, false), (false, true)] {
        let (listener, client) = logout_fixture(false).await;
        let profile = tempfile::tempdir().unwrap();
        let open = || LocalState::open_at(profile.path(), client.server(), USER).unwrap();
        let mut store = open();
        store.set_draft(ROOM, None, "A on disk").unwrap();
        store
            .set_draft("neighbor", None, "neighbor on disk")
            .unwrap();
        let attempt = PendingSend {
            pending_id: "held-attempt".into(),
            channel_id: ROOM.into(),
            root_id: None,
            body: "A on disk".into(),
            file_ids: vec![],
        };
        store.record_send(&attempt).unwrap();
        let writer = DraftWriter::start(open(), || {}).unwrap();

        let ui = Postroom::new().unwrap();
        let state = Ui::default();
        let mut controller = Controller {
            epoch: 5,
            session: Some(credentials::temporary(&client)),
            client: Some(client),
            store: Some(store),
            writer: Some(writer),
            draft_display: state.lock().unwrap().draft_display.clone(),
            ..Controller::default()
        };
        let (commands, mut receiver) = mpsc::unbounded_channel();
        wire_callbacks(
            &ui,
            &state,
            &commands,
            &controller.navigation,
            &controller.visibility,
        );
        let room = Destination {
            room: ROOM.into(),
            root: None,
        };
        let neighbor = Destination {
            room: "neighbor".into(),
            root: None,
        };
        controller.workspace.selection.room(Some(ROOM.into()));
        controller.ensure_editors();
        let old = Arc::new(controller.snapshot());
        render(
            &ui,
            &state,
            &controller.navigation,
            &controller.visibility,
            Arc::clone(&old),
        );
        if already_accepted {
            controller.edit_local_draft(
                &room,
                Draft {
                    text: "newer accepted edit".into(),
                    edit: 7,
                },
            );
        }
        controller.refresh_directory();
        let (mut delayed, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
        assert!(
            request(&mut delayed)
                .await
                .0
                .starts_with("GET /chat/api/v4/users/me/teams ")
        );

        if stop_before_expiry {
            // The native loop can stop while the 401 response is still held.
            ui.invoke_change_draft("final input".into(), false);
            let state = state.lock().unwrap();
            state.draft_display.stop(&state.pending);
        }
        delayed
            .write_all(
                b"HTTP/1.1 401 Unauthorized\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            )
            .await
            .unwrap();
        drop(delayed);
        finish(&mut controller).await;
        assert!(!controller.snapshot().signed_in);
        if !stop_before_expiry {
            let (response, saved) = tokio::sync::oneshot::channel();
            controller.command(Command::CheckDrafts(response));
            assert!(
                !saved.await.unwrap(),
                "quit must wait for the still-visible editor"
            );
            assert!(
                !controller.ready_for_authentication(),
                "sign-in cannot overtake the handoff"
            );
            ui.invoke_change_draft("final input".into(), false);
            {
                let mut state = state.lock().unwrap();
                state.pending.insert(
                    neighbor.clone(),
                    Draft {
                        text: "unrelated pending".into(),
                        edit: 99,
                    },
                );
            }
            let mut older_route = (*old).clone();
            older_route.selection.room(Some("neighbor".into()));
            render(
                &ui,
                &state,
                &controller.navigation,
                &controller.visibility,
                Arc::new(older_route),
            );
            assert_eq!(
                state.lock().unwrap().view.selection.room.as_deref(),
                Some(ROOM)
            );
        }

        let late = state.lock().unwrap().pending[&room].clone();
        controller.command(receiver.try_recv().unwrap());
        assert!(
            controller.workspace.drafts.entries.is_empty(),
            "ordinary Edit from the expired epoch is stale"
        );
        assert!(controller.retained_draft_inputs.is_empty());
        if !stop_before_expiry {
            let expired = Arc::new(controller.snapshot());
            render(
                &ui,
                &state,
                &controller.navigation,
                &controller.visibility,
                Arc::clone(&expired),
            );
            assert!(state.lock().unwrap().pending.is_empty());
            state.lock().unwrap().pending.insert(
                room.clone(),
                Draft {
                    text: "replayed handoff".into(),
                    edit: 100,
                },
            );
            render(
                &ui,
                &state,
                &controller.navigation,
                &controller.visibility,
                expired,
            );
        }

        assert!(
            controller
                .expired_draft_writes
                .as_ref()
                .unwrap()
                .writer
                .as_ref()
                .unwrap()
                .fence()
        );
        assert_eq!(controller.drafts_ready_for_exit(), already_accepted);
        assert!(controller.ready_for_authentication());
        if already_accepted {
            assert!(controller.retained_draft_inputs.is_empty());
        } else {
            let retained = controller.retained_draft_inputs.first().unwrap();
            assert_eq!(retained.epoch, old.epoch);
            assert_eq!(retained.edits, HashMap::from([(room, late)]));
        }
        let store = LocalState::open_at(profile.path(), &old.server, USER).unwrap();
        assert_eq!(
            store.try_draft(ROOM, None).unwrap(),
            if already_accepted {
                "newer accepted edit"
            } else {
                "A on disk"
            },
        );
        assert_eq!(
            store.try_draft("neighbor", None).unwrap(),
            "neighbor on disk"
        );
        assert_eq!(store.pending_sends().unwrap(), [attempt]);
        assert!(controller.jobs.is_empty());
    }
}

#[tokio::test]
async fn unavailable_retained_discard_targets_only_one_proven_entry_without_metadata() {
    use retained_drafts::{Action, Content, Panel};

    for (deleted_thread, ambiguous, malformed, confirmation, close_before_completion, rejoin) in [
        (true, false, false, 404, false, None),
        (false, false, false, 403, false, None),
        (false, false, false, 200, false, None),
        (false, false, false, 503, false, None),
        (false, false, false, 403, true, None),
        (true, true, false, 404, false, None),
        (false, false, true, 403, false, None),
        (false, false, false, 403, false, Some("private-room")),
        (true, false, false, 404, false, Some("private-room")),
        (false, false, false, 403, false, Some("neighbor")),
    ] {
        let (listener, client) = logout_fixture(false).await;
        let inaccessible = Destination {
            room: "private-room".into(),
            root: deleted_thread.then(|| "deleted-root".into()),
        };
        let neighbor = Destination {
            room: "neighbor".into(),
            root: None,
        };
        let secret = Draft {
            text: "retained private text".into(),
            edit: 4,
        };
        let kept = Draft {
            text: "neighbor retained text".into(),
            edit: 5,
        };
        let handle = session_handle(1, 1);
        let remembered =
            credentials::SharedProfile::new(vec![(handle.clone(), credentials::verified(&client))]);
        remembered.scope(async {
        let binding = runtime::fixture_remembered_binding(&client, &handle);
        let mut controller = Controller {
            epoch: 5,
            client: Some(client),
            session: Some(binding.clone()),
            retained_draft_inputs: vec![
                RetainedDraftInput {
                    restore_receipts: HashMap::new(),
                    continuity: runtime::RetainedContinuity::capture(&binding),
                    binding: binding.clone(),
                    epoch: 1,
                    edits: HashMap::from([(inaccessible.clone(), secret.clone())]),
                },
                RetainedDraftInput {
                    restore_receipts: HashMap::new(),
                    continuity: runtime::RetainedContinuity::capture(&binding),
                    binding,
                    epoch: 3,
                    edits: HashMap::from([(neighbor.clone(), kept.clone())]),
                },
            ],
            ..Controller::default()
        };
        let (epoch, intent) = (controller.epoch, controller.intent);
        let action = |ctrl: &mut Controller, action| {
            ctrl.command(Command::RetainedDraft(epoch, intent, action));
        };
        action(&mut controller, Action::ReviewUnavailable);
        assert!(controller.jobs.is_empty());
        assert_eq!(controller.snapshot().retained_drafts, Panel::default());
        controller.retained_review.manual_sign_in = true;
        assert!(controller.snapshot().retained_drafts.unavailable);
        action(&mut controller, Action::ReviewUnavailable);
        let pending = controller.snapshot().retained_drafts.review.unwrap();
        assert_eq!(pending.content, Content::Checking);
        assert!(pending.destination.is_none());
        action(&mut controller, Action::Discard(pending.ticket));
        assert_eq!(controller.retained_draft_inputs.len(), 2);

        let (stop, mut stopped) = tokio::sync::oneshot::channel();
        let (held, checking_request) = tokio::sync::oneshot::channel();
        let (release, mut released) = tokio::sync::oneshot::channel();
        let fixture = tokio::spawn(async move {
            let mut held = Some(held);
            let mut target_checks = 0;
            let target_path = if deleted_thread {
                "/chat/api/v4/posts/deleted-root"
            } else {
                "/chat/api/v4/channels/private-room/members/isolated-user"
            };
            loop {
                let (mut stream, _) = tokio::select! {
                    _ = &mut stopped => break,
                    connection = listener.accept() => connection.unwrap(),
                };
                let (line, _) = request(&mut stream).await;
                let (method, path) = line.split_once(' ').unwrap();
                let (path, _) = path.split_once(' ').unwrap();
                assert_eq!(method, "GET");
                if path == target_path {
                    target_checks += 1;
                    if target_checks == 2 && rejoin.is_some() {
                        held.take().unwrap().send(()).unwrap();
                        (&mut released).await.unwrap();
                    }
                }
                match path {
                    "/chat/api/v4/channels/private-room" | "/chat/api/v4/channels/neighbor" => {
                        json_reply(
                            stream,
                            json!({
                            "id": if malformed && path.ends_with("/private-room") {
                                "wrong-room"
                            } else {
                                path.rsplit('/').next().unwrap()
                            },
                                "team_id": "team",
                                "type": "P",
                                "name": "protected-channel-name",
                                "display_name": "Protected channel name",
                            }),
                        )
                        .await;
                    }
                    "/chat/api/v4/posts/deleted-root" if deleted_thread => {
                        stream.write_all(b"HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").await.unwrap();
                    }
                    "/chat/api/v4/channels/private-room/members/isolated-user"
                        if !deleted_thread =>
                    {
                        if target_checks == 2 && confirmation == 200 {
                            json_reply(stream, json!({"channel_id":"private-room","user_id":USER}))
                                .await;
                        } else {
                            let status = if target_checks == 2 && confirmation == 503 {
                                "503 Service Unavailable"
                            } else {
                                "403 Forbidden"
                            };
                            stream.write_all(format!(
                                "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
                            ).as_bytes()).await.unwrap();
                        }
                    }
                    "/chat/api/v4/channels/neighbor/members/isolated-user" if ambiguous => {
                        stream.write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").await.unwrap();
                    }
                    "/chat/api/v4/channels/neighbor/members/isolated-user" => {
                        json_reply(stream, json!({"channel_id":"neighbor","user_id":USER})).await;
                    }
                    _ => panic!("unexpected request: {line}"),
                }
            }
        });
        finish(&mut controller).await;
        let view = controller.snapshot().retained_drafts.review.unwrap();
        assert_eq!(view.ticket, pending.ticket);
        assert!(view.destination.is_none());
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        action(
            &mut controller,
            Action::RequestCopy(view.ticket, tx),
        );
        assert!(matches!(rx.try_recv(), Ok(None)));
        if ambiguous || malformed {
            assert_eq!(view.content, Content::Unavailable);
            action(&mut controller, Action::Discard(view.ticket));
            assert_eq!(controller.retained_draft_inputs.len(), 2);
            assert_eq!(
                controller.retained_draft_inputs[0].edits[&inaccessible],
                secret
            );
        } else {
            assert_eq!(view.content, Content::DiscardUnavailable);
            controller.command(Command::RetainedDraft(
                epoch - 1,
                intent,
                Action::Discard(view.ticket),
            ));
            assert_eq!(controller.retained_draft_inputs.len(), 2);
            action(&mut controller, Action::Discard(view.ticket));
            let checking = controller.snapshot().retained_drafts.review.unwrap();
            assert_eq!(checking.content, Content::Checking);
            assert!(checking.destination.is_none());
            assert_eq!(
                controller.retained_draft_inputs[0].edits[&inaccessible],
                secret
            );
            if let Some(room) = rejoin {
                timeout(WAIT, checking_request).await.unwrap().unwrap();
                let membership = controller.membership_revision;
                controller.live_event(Some(LiveEvent::MembershipAdded {
                    room: room.into(),
                    team: "team".into(),
                }));
                assert_eq!(controller.membership_revision, membership);
                release.send(()).unwrap();
            }
            let completed = timeout(WAIT, controller.jobs.join_next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            if close_before_completion {
                action(&mut controller, Action::Close(checking.ticket));
            }
            controller.complete(completed);
            assert!(controller.snapshot().retained_drafts.review.is_none());
            if !close_before_completion
                && rejoin != Some(inaccessible.room.as_str())
                && matches!(confirmation, 403 | 404)
            {
                assert_eq!(controller.retained_draft_inputs.len(), 1);
            } else {
                assert_eq!(controller.retained_draft_inputs.len(), 2);
                assert_eq!(
                    controller.retained_draft_inputs[0].edits[&inaccessible],
                    secret
                );
            }
        }
        stop.send(()).unwrap();
        timeout(WAIT, fixture).await.unwrap().unwrap();
        assert_eq!(
            controller.retained_draft_inputs.last().unwrap().edits,
            HashMap::from([(neighbor, kept)])
        );
        assert!(!controller.drafts_ready_for_exit());
        }).await;
    }
}

#[tokio::test]
async fn retained_input_requires_current_manual_sign_in_and_exact_live_access() {
    use retained_drafts::{Action, Content, Panel};

    let (listener, client) = logout_fixture(false).await;
    let profile = tempfile::tempdir().unwrap();
    let mut store = LocalState::open_at(profile.path(), client.server(), USER).unwrap();
    let room = Destination {
        room: ROOM.into(),
        root: None,
    };
    let neighbor = Destination {
        room: "neighbor".into(),
        root: None,
    };
    let kept = Draft {
        text: "A from the retired writer".into(),
        edit: 8,
    };
    let current = Draft {
        text: "A edited after reauthentication".into(),
        edit: 12,
    };
    store.set_draft(ROOM, None, &current.text).unwrap();
    let pending = PendingSend {
        pending_id: "held-attempt".into(),
        channel_id: ROOM.into(),
        root_id: None,
        body: "previous send".into(),
        file_ids: vec![],
    };
    store.record_send(&pending).unwrap();
    let handle = session_handle(1, 1);
    let remembered =
        credentials::SharedProfile::new(vec![(handle.clone(), credentials::verified(&client))]);
    remembered
        .scope(async {
            let binding = runtime::fixture_remembered_binding(&client, &handle);
            let writer_store = LocalState::open_at(profile.path(), client.server(), USER).unwrap();
            let writer = DraftWriter::start(writer_store, || {}).unwrap();
            let mut controller = Controller {
                epoch: 2,
                session: Some(binding.clone()),
                client: Some(client),
                store: Some(store),
                writer: Some(writer),
                retained_draft_inputs: vec![RetainedDraftInput {
                    restore_receipts: HashMap::new(),
                    continuity: runtime::RetainedContinuity::capture(&binding),
                    binding,
                    epoch: 0,
                    edits: HashMap::from([
                        (room.clone(), kept.clone()),
                        (neighbor.clone(), kept.clone()),
                    ]),
                }],
                ..Controller::default()
            };
            const TEAM: &str = "team";
            controller.workspace.selection.team = TEAM.into();
            controller.workspace.selection.room(Some(ROOM.into()));
            controller.view_ready = Some(controller.workspace.selection.clone());
            controller.workspace.drafts.edit(&room, current.clone());
            controller.restore_attempts();
            let action = |ctrl: &mut Controller, action| {
                ctrl.command(Command::RetainedDraft(ctrl.epoch, ctrl.intent, action));
            };
            action(&mut controller, Action::Review(room.clone()));
            assert!(
                controller.jobs.is_empty(),
                "automatic resume cannot review retained input"
            );
            assert_eq!(controller.snapshot().retained_drafts, Panel::default());
            let (tx, rx) = tokio::sync::oneshot::channel();
            controller.command(Command::CheckDrafts(tx));
            assert!(!rx.await.unwrap());

            controller.retained_review.manual_sign_in = true;
            action(&mut controller, Action::Review(neighbor.clone()));
            assert!(
                controller.jobs.is_empty(),
                "an unselected room cannot be reviewed"
            );
            for (http_status, superseded, revoke) in [
                (403, false, false),
                (200, true, false),
                (200, false, true),
                (200, false, false),
            ] {
                action(&mut controller, Action::Review(room.clone()));
                let checking = controller.snapshot().retained_drafts.review.unwrap();
                assert_eq!(checking.content, Content::Checking);
                controller.complete(Job::RetainedDraft(1, checking.ticket, Ok(true)));
                assert_eq!(
                    controller
                        .snapshot()
                        .retained_drafts
                        .review
                        .unwrap()
                        .content,
                    Content::Checking
                );
                action(&mut controller, Action::Discard(checking.ticket));
                assert_eq!(
                    controller
                        .retained_draft_inputs
                        .first()
                        .unwrap()
                        .edits
                        .len(),
                    2
                );

                timeout(WAIT, get_draft_fixture(
            &listener,
            &format!("/chat/api/v4/channels/{ROOM}"),
            json!({"id":ROOM,"team_id":TEAM,"type":"P","name":"private","display_name":"Private"}),
        )).await.unwrap();
                let (mut membership, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
                assert_eq!(
                    request(&mut membership).await.0,
                    format!("GET /chat/api/v4/channels/{ROOM}/members/{USER} HTTP/1.1")
                );
                if superseded {
                    controller.navigation.fetch_add(1, Ordering::AcqRel);
                    assert!(controller.snapshot().retained_drafts.review.is_none());
                    controller.workspace.selection.room(Some("neighbor".into()));
                    controller.workspace.selection.room(Some(ROOM.into()));
                    controller.view_ready = Some(controller.workspace.selection.clone());
                    controller.intent = controller.navigation.load(Ordering::Acquire);
                }
                if http_status == 200 {
                    json_reply(membership, json!({"channel_id": ROOM, "user_id": USER})).await;
                } else {
                    membership
                .write_all(
                    b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                )
                .await
                .unwrap();
                }
                finish(&mut controller).await;
                let review = controller.snapshot().retained_drafts.review;
                if superseded {
                    assert!(review.is_none());
                } else if http_status == 403 {
                    assert_eq!(review.unwrap().content, Content::Unavailable);
                } else {
                    let ready = review.unwrap();
                    let Content::Ready(ticket) = ready.content else {
                        panic!("expected a preview ticket")
                    };
                    let (reply, mut text) = tokio::sync::oneshot::channel();
                    action(
                        &mut controller,
                        Action::ConsumeText(retained_drafts::TextUse::Preview, ticket, reply),
                    );
                    assert_eq!(text.try_recv().unwrap().unwrap().1, kept.text);
                    if revoke {
                        controller.membership_revision += 1;
                        assert!(controller.snapshot().retained_drafts.review.is_none());
                        action(&mut controller, Action::Discard(ready.ticket));
                        assert!(
                            controller
                                .retained_draft_inputs
                                .first()
                                .unwrap()
                                .edits
                                .contains_key(&room)
                        );
                    }
                }
            }

            let ready = controller.snapshot().retained_drafts.review.unwrap();
            assert_eq!(controller.snapshot().draft, current);
            assert!(!controller.drafts_ready_for_exit());
            action(&mut controller, Action::Discard(ready.ticket));
            assert!(!controller.snapshot().retained_drafts.channel);
            assert!(
                controller
                    .retained_draft_inputs
                    .first()
                    .unwrap()
                    .edits
                    .contains_key(&neighbor)
            );
            assert!(!controller.drafts_ready_for_exit());
            let store = controller.store.as_ref().unwrap();
            assert_eq!(store.try_draft(ROOM, None).unwrap(), current.text);
            assert_eq!(store.pending_sends().unwrap(), [pending]);
            assert!(controller.jobs.is_empty());
        })
        .await;
}

#[tokio::test]
async fn rejected_resume_never_retires_a_replacement_or_resumes_the_neighbor() {
    use credentials::{CALLS, PROFILES, SavedProfiles};
    use std::cell::RefCell;

    let (listener, client) = logout_fixture(true).await;
    let profile = tempfile::tempdir().unwrap();
    let mut store = LocalState::open_at(profile.path(), client.server(), USER).unwrap();
    store.set_draft(ROOM, None, "A kept draft").unwrap();
    let pending = PendingSend {
        pending_id: "held-attempt".into(),
        channel_id: ROOM.into(),
        root_id: None,
        body: "A sent body".into(),
        file_ids: vec![],
    };
    store.record_send(&pending).unwrap();
    let old = session_handle(1, 1);
    let replacement = session_handle(1, 2);
    let neighbor = session_handle(2, 1);
    let saved = |user: &str| SavedSession {
        server: client.server().into(),
        user_id: user.into(),
        token: format!("fixture-{user}"),
        login_session: true,
    };
    let mut controller = Controller::default();

    PROFILES.scope(RefCell::new(SavedProfiles {
        active: Some(old.clone()),
        entries: vec![(old, saved(USER)), (neighbor.clone(), saved("neighbor"))],
        current_known: true,
        uncertain: None,
    }), CALLS.scope(Default::default(), async {
        controller.command(Command::Resume);
        let (mut response, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
        let (headers, _) = request_with_headers(&mut response).await;
        assert!(headers.starts_with("GET /chat/api/v4/users/me "));
        assert!(headers.lines().any(|line| line.eq_ignore_ascii_case(
            &format!("Authorization: Bearer fixture-{USER}")
        )));

        // Replace A1 and select B while that same network request is held.
        PROFILES.with(|state| {
            let mut state = state.borrow_mut();
            state.entries[0] = (replacement.clone(), saved(USER));
            state.active = Some(neighbor.clone());
        });
        response.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
        drop(response);
        finish(&mut controller).await;
        assert!(!controller.snapshot().signed_in);
        assert!(controller.snapshot().error.contains("expired"));
        controller.command(Command::Resume);
        assert!(controller.jobs.is_empty(), "a rejected resume may not fall through to B");

        PROFILES.with(|state| {
            let state = state.borrow();
            assert_eq!(state.active.as_ref(), Some(&neighbor));
            assert_eq!(state.entries[0].0, replacement);
            assert_eq!(state.entries[1].0, neighbor);
        });
        CALLS.with(|calls| assert_eq!(&*calls.borrow(), &["resume exact handle", "forget exact handle"]));
        assert_eq!(store.try_draft(ROOM, None).unwrap(), "A kept draft");
        assert_eq!(store.pending_sends().unwrap(), [pending]);
    })).await;
}

#[tokio::test]
async fn uncertain_publication_preserves_the_candidate_without_exposing_a_worker() {
    use credentials::{CALLS, PROFILES, SavedProfiles};
    use std::cell::RefCell;

    let (_server, client) = logout_fixture(true).await;
    let candidate = session_handle(1, 2);
    let neighbor = session_handle(2, 1);
    let previous = SavedSession {
        server: client.server().into(),
        user_id: "neighbor".into(),
        token: "neighbor-fixture".into(),
        login_session: true,
    };
    let remembered = credentials::verified(&client);
    let mut controller = Controller::default();
    PROFILES
        .scope(
            RefCell::new(SavedProfiles {
                active: Some(neighbor.clone()),
                entries: vec![
                    (candidate.clone(), remembered),
                    (neighbor.clone(), previous),
                ],
                current_known: true,
                uncertain: Some(candidate),
            }),
            CALLS.scope(Default::default(), async {
                controller.accept_authenticated(client, None);
                assert!(controller.uncertain_commit.is_some());
                assert!(!controller.snapshot().signed_in);
                assert!(controller.store.is_none() && controller.writer.is_none());
                assert!(controller.snapshot().error.contains("determine whether"));
                assert!(!controller.ready_for_authentication());

                PROFILES.with(|state| state.borrow_mut().current_known = true);
                assert!(controller.ready_for_authentication());
                assert!(controller.uncertain_commit.is_none());
                assert!(!controller.snapshot().signed_in);
                PROFILES.with(|state| assert_eq!(state.borrow().active.as_ref(), Some(&neighbor)));
                CALLS.with(|calls| assert_eq!(&*calls.borrow(), &["publication uncertain"]));
            }),
        )
        .await;
}

#[tokio::test]
async fn explicit_logout_survives_pre_unlink_failure_and_quit() {
    use credentials::{FakeCatalog, PROFILE, PROFILES, SavedProfiles};
    use std::cell::RefCell;

    for (password, quit_before_retry) in [(true, false), (true, true), (false, false)] {
        let (listener, client) = logout_fixture(password).await;
        let temp = tempfile::tempdir().unwrap();
        let server = client.server().to_owned();
        let a = session_handle(1, 1);
        let b = session_handle(2, 1);
        let b_saved = SavedSession {
            server: server.clone(),
            user_id: "neighbor".into(),
            token: "neighbor-fixture".into(),
            login_session: true,
        };
        let open = |user| LocalState::open_at(temp.path(), &server, user).unwrap();
        open(USER)
            .set_draft(ROOM, None, "A kept until unlink")
            .unwrap();
        open("neighbor").set_draft(ROOM, None, "B remains").unwrap();
        let state = SavedProfiles {
            active: Some(a.clone()),
            entries: vec![
                (a.clone(), credentials::verified(&client)),
                (b.clone(), b_saved),
            ],
            current_known: true,
            uncertain: None,
        };

        PROFILE
            .scope(
                temp.path().to_owned(),
                PROFILES.scope(RefCell::new(state), async {
                    let sessions = Sessions::with_catalog(FakeCatalog);
                    let resume = sessions.prepare_resume().unwrap().unwrap();
                    let binding = sessions
                        .finish_resume(resume, &server, USER)
                        .unwrap()
                        .unwrap();
                    let mut controller = Controller {
                        session: Some(binding),
                        client: Some(client),
                        store: Some(open(USER)),
                        ..Controller::default()
                    };
                    // Fail before removing A from the index. The test can observe
                    // the actual fake index while the catalog API reports a failure.
                    PROFILES.with(|state| state.borrow_mut().current_known = false);
                    controller.sign_out();
                    assert!(!controller.snapshot().signed_in);
                    assert!(
                        controller
                            .snapshot()
                            .error
                            .contains("Couldn’t confirm removal")
                    );
                    assert!(matches!(
                        controller.retirement,
                        Some(SessionRetirement::SignOut {
                            unlink_confirmed: false,
                            ..
                        })
                    ));
                    PROFILES.with(|state| assert_eq!(state.borrow().active.as_ref(), Some(&a)));
                    assert_eq!(
                        open(USER).try_draft(ROOM, None).unwrap(),
                        "A kept until unlink"
                    );

                    if password {
                        let serve = async {
                            let (mut socket, _) =
                                timeout(WAIT, listener.accept()).await.unwrap().unwrap();
                            let (headers, _) = request_with_headers(&mut socket).await;
                            assert!(headers.starts_with("POST /chat/api/v4/users/logout "));
                            assert!(headers.lines().any(|line| {
                                line.eq_ignore_ascii_case("Authorization: Bearer login-session")
                            }));
                            json_reply(socket, json!({"status":"OK"})).await;
                        };
                        if quit_before_retry {
                            {
                                let mut closing =
                                    std::pin::pin!(controller.await_logout_for_exit());
                                std::future::poll_fn(|cx| {
                                    assert!(
                                        std::future::Future::poll(closing.as_mut(), cx)
                                            .is_pending()
                                    );
                                    std::task::Poll::Ready(())
                                })
                                .await;
                                tokio::join!(serve, closing);
                            }
                            assert!(controller.retirement.is_some());
                            PROFILES.with(|state| {
                                let state = state.borrow();
                                assert_eq!(state.active.as_ref(), Some(&a));
                                assert_eq!(state.entries.len(), 2);
                            });
                        } else {
                            tokio::join!(serve, finish_logout(&mut controller));
                            assert_eq!(
                                controller.snapshot().status,
                                "The server session ended. Local sign-out is still pending."
                            );
                            assert!(
                                controller
                                    .snapshot()
                                    .error
                                    .contains("Couldn’t confirm removal")
                            );
                        }
                    }

                    assert!(controller.logout.is_none());
                    if !quit_before_retry {
                        PROFILES.with(|state| state.borrow_mut().current_known = true);
                        assert!(controller.ready_for_authentication());
                        assert!(controller.retirement.is_none());
                        assert!(
                            controller.logout.is_none(),
                            "local retry cannot schedule another POST"
                        );
                        PROFILES.with(|state| {
                            let state = state.borrow();
                            assert!(state.active.is_none());
                            assert_eq!(state.entries.len(), 1);
                            assert_eq!(state.entries[0].0, b);
                        });
                        assert_eq!(open(USER).try_draft(ROOM, None).unwrap(), "");
                    }
                    assert_eq!(open("neighbor").try_draft(ROOM, None).unwrap(), "B remains");
                    assert!(
                        timeout(Duration::from_millis(100), listener.accept())
                            .await
                            .is_err()
                    );
                }),
            )
            .await;
    }
}
