use super::*;
use crate::workspace::Draft;
use mm_client::{Client, FileInfo};
use serde_json::{Value, json};
use std::sync::atomic::Ordering;
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
    time::timeout,
};

async fn respond(mut socket: TcpStream, status: &str, data: Value) {
    let body = data.to_string();
    socket.write_all(format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len(),
    ).as_bytes()).await.unwrap();
}

async fn request(listener: &TcpListener, path: &str) -> TcpStream {
    let (mut socket, _) = listener.accept().await.unwrap();
    let (headers, _) = super::super::send_tests::request_with_headers(&mut socket).await;
    assert_eq!(
        headers.lines().next().unwrap(),
        format!("GET {path} HTTP/1.1")
    );
    socket
}

async fn fixture() -> (TcpListener, Controller) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (client, ()) = tokio::join!(Client::resume(&url, "fixture-token"), async {
        respond(
            request(&listener, "/api/v4/users/me").await,
            "200 OK",
            json!({"id":"viewer","username":"fixture"}),
        )
        .await;
    });
    let mut ctrl = Controller::default();
    ctrl.install_directory(super::super::tests::directory_fixture("alpha", &["room"]));
    ctrl.client = Some(client.unwrap());
    ctrl.workspace.select_room(Some("room".into()));
    ctrl.view_dirty = false;
    (listener, ctrl)
}

fn dwell(ctrl: &Controller, now: Instant, channel: bool, reply: bool) {
    let address = ctrl.posting_address();
    ctrl.posting_visibility
        .sample(address.clone(), channel, reply, now - DWELL);
    ctrl.posting_visibility.sample(address, channel, reply, now);
}

#[tokio::test]
async fn posting_check_waits_for_confirmed_visible_history_and_cancels_when_hidden() {
    timeout(Duration::from_secs(5), async {
        let (listener, mut ctrl) = fixture().await;
        let now = Instant::now();
        dwell(&ctrl, now, true, false);
        ctrl.maybe_check_posting(now);
        assert!(
            ctrl.jobs.is_empty(),
            "no check while first history is unconfirmed"
        );

        ctrl.view_ready = Some(ctrl.workspace.selection.clone());
        ctrl.maybe_check_posting(now);
        let held = request(&listener, "/api/v4/channels/room").await;
        ctrl.posting_visibility.clear();
        let job = ctrl.jobs.join_next().await.unwrap().unwrap();
        assert!(matches!(&job, Job::PostingAccess(_, None)));
        ctrl.complete(job);
        drop(held);
        ctrl.maybe_check_posting(Instant::now());
        assert!(
            ctrl.jobs.is_empty(),
            "a hidden editor cannot schedule a check"
        );
        assert_eq!(ctrl.posting_restrictions(), Restrictions::default());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn posting_check_gates_normal_and_deferred_dispatch_and_keeps_draft_and_files() {
    timeout(Duration::from_secs(5), async {
        let (listener, mut ctrl) = fixture().await;
        ctrl.view_ready = Some(ctrl.workspace.selection.clone());
        let now = Instant::now();
        dwell(&ctrl, now, true, false);
        ctrl.maybe_check_posting(now);
        respond(
            request(&listener, "/api/v4/channels/room").await,
            "200 OK",
            json!({"id":"room","type":"P","team_id":"alpha","delete_at":123}),
        )
        .await;
        respond(
            request(&listener, "/api/v4/channels/room/members/viewer").await,
            "200 OK",
            json!({"channel_id":"room","user_id":"viewer","roles":"channel_user"}),
        )
        .await;
        super::super::send_tests::finish(&mut ctrl).await;
        let key = ctrl.workspace.selection.destination(false).unwrap();
        let draft = Draft {
            text: "kept".into(),
            edit: 1,
        };
        let file = FileInfo {
            id: "file".into(),
            name: "notes.txt".into(),
            size: None,
            mime_type: None,
        };
        ctrl.attachments.insert(key.clone(), vec![file.clone()]);
        ctrl.send(key.clone(), draft.clone(), vec![file.id.clone()]);
        ctrl.dispatch_send(key.clone(), draft.clone(), vec![file.id.clone()]);
        assert_eq!(
            ctrl.posting_restriction(&key),
            Some(PostingRestriction::ArchivedChannel)
        );
        assert_eq!(ctrl.workspace.drafts.entries.get(&key), Some(&draft));
        assert_eq!(ctrl.attachments.get(&key).unwrap(), &[file]);
        assert!(ctrl.workspace.drafts.attempts.is_empty());
        assert!(ctrl.error.is_empty() && ctrl.jobs.is_empty());

        for _ in 0..3 {
            dwell(&ctrl, now, true, false);
            ctrl.maybe_check_posting(now);
            assert!(ctrl.jobs.is_empty(), "an observed address must not poll");
        }
        ctrl.refresh_posting_access(ctrl.posting_address());
        assert!(ctrl.posting_restriction(&key).is_none());
        dwell(&ctrl, now, true, false);
        ctrl.maybe_check_posting(now);
        assert!(
            !ctrl.jobs.is_empty(),
            "explicit recheck can schedule one new probe"
        );
        let old = ctrl.posting_address();
        assert!(ctrl.live_event(Some(mm_client::LiveEvent::Connected)));
        assert!(ctrl.posting_access.pending.is_none());
        assert!(ctrl.view_ready.is_none());
        assert_ne!(ctrl.posting_address(), old);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn stale_posting_restrictions_do_not_change_the_active_editor() {
    for changed in ["membership", "intent", "epoch", "thread"] {
        let (_listener, mut ctrl) = fixture().await;
        let address = ctrl.posting_address();
        ctrl.posting_access.observe(&address);
        let check = ctrl
            .posting_access
            .next_check(&address, true, false)
            .unwrap();
        let handle = ctrl.jobs.spawn(std::future::pending());
        ctrl.posting_access.pending = Some((check.clone(), handle));
        match changed {
            "membership" => ctrl.membership_revision += 1,
            "intent" => ctrl.navigation.store(ctrl.intent + 1, Ordering::Release),
            "epoch" => ctrl.epoch += 1,
            "thread" => ctrl.workspace.select_thread(Some("new-root".into())),
            _ => unreachable!(),
        }
        ctrl.complete_posting_access(
            check,
            Some(ChannelPostingAccess {
                top_level: PostingAccess::ReadOnly(PostingRestriction::ArchivedChannel),
                reply: None,
            }),
        );
        assert!(!ctrl.denied.contains_key("room"), "{changed}");
        assert_eq!(ctrl.posting_restrictions(), Restrictions::default());
    }
}

#[tokio::test]
async fn posting_exact_missing_membership_rejects_the_current_room() {
    for race in [
        "current",
        "notification",
        "other-room",
        "rejoin",
        "new-session",
    ] {
        timeout(Duration::from_secs(5), async {
            let (listener, mut ctrl) = fixture().await;
            ctrl.view_ready = Some(ctrl.workspace.selection.clone());
            let now = Instant::now();
            dwell(&ctrl, now, true, false);
            ctrl.maybe_check_posting(now);
            respond(
                request(&listener, "/api/v4/channels/room").await,
                "200 OK",
                json!({"id":"room","type":"P","team_id":"alpha","delete_at":0}),
            )
            .await;
            respond(
                request(&listener, "/api/v4/channels/room/members/viewer").await,
                "404 Not Found",
                json!({"id":"app.channel.get_member.missing.app_error"}),
            )
            .await;
            let completed = ctrl.jobs.join_next().await.unwrap().unwrap();
            match race {
                "notification" => {
                    ctrl.navigation.store(ctrl.intent + 1, Ordering::Release);
                    ctrl.posting_access.invalidate();
                }
                "other-room" => {
                    ctrl.live_event(Some(mm_client::LiveEvent::MembershipChanged(Some(
                        "other".into(),
                    ))));
                }
                "rejoin" => {
                    ctrl.live_event(Some(mm_client::LiveEvent::MembershipAdded {
                        room: "room".into(),
                        team: "alpha".into(),
                    }));
                }
                "new-session" => ctrl.epoch += 1,
                _ => {}
            }
            ctrl.complete(completed);
            if race == "new-session" {
                assert!(!ctrl.denied.contains_key("room"));
                assert_eq!(ctrl.workspace.selection.room.as_deref(), Some("room"));
                return;
            }
            assert!(ctrl.denied.contains_key("room"), "{race}");
            assert_eq!(ctrl.denied.get("room").map(String::as_str), Some("alpha"));
            assert!(ctrl.workspace.selection.room.is_none());
            if race == "rejoin" {
                respond(
                    request(&listener, "/api/v4/channels/room/members/viewer").await,
                    "200 OK",
                    json!({"channel_id":"room","user_id":"viewer"}),
                )
                .await;
                super::super::send_tests::finish(&mut ctrl).await;
                assert!(
                    ctrl.denied.contains_key("room"),
                    "wait for a fresh directory"
                );
            }
        })
        .await
        .unwrap();
    }
}
