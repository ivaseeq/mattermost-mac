use super::{
    Command, Controller, ExitMode, ForegroundPorts, HeldWorker, Ordering, WorkerCommand,
    WorkerEvent, WorkerExit,
};
use crate::controller::{
    Job,
    cancel_navigation_test::{accept_original, answer_original, reply_json},
    send_tests,
    tests::history_post,
};
use mm_client::{LiveEvent, Room};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot},
    time::{Instant, timeout},
};

const TEAM: &str = "alpha";
const SOURCE: &str = "source";
const TARGET: &str = "target-room";
const OTHER: &str = "other-room";
const ROOT: &str = "source-root";
const ORIGINAL: &str = "target-post";
const EPOCH: u64 = 5;
const DEADLINE: Duration = Duration::from_secs(8);

#[tokio::test]
async fn reconnect_opens_only_the_latest_explicit_room() {
    for refresh_first in [false, true] {
        timeout(DEADLINE, async {
            let (mut fixture, held) = Reconnect::start().await;
            let mut held = Some(held);
            let first = fixture.next_intent();
            fixture.select(EPOCH, first, OTHER).await;
            let latest = fixture.next_intent();

            if refresh_first {
                fixture.finish_backfill(held.take().unwrap()).await;
                assert!(!fixture.controller.foreground_ready());
            }

            fixture.select(EPOCH - 1, latest, OTHER).await;
            assert_eq!(fixture.controller.intent, first);
            fixture.select(EPOCH, latest, TARGET).await;
            fixture.select(EPOCH, first, OTHER).await;
            assert_eq!(fixture.controller.intent, latest);

            if let Some(held) = held {
                fixture.finish_backfill(held).await;
            }
            fixture.controller.resume_foreground_navigation();
            fixture.finish_selection(latest, TARGET, None).await;
            fixture.next_click(SOURCE).await;
        })
        .await
        .expect("latest selection and the next click must finish");
    }
}

#[tokio::test]
async fn reconnect_opens_thread_from_the_refreshed_timeline() {
    timeout(DEADLINE, async {
        let (mut fixture, held) = Reconnect::start().await;
        let intent = fixture.next_intent();
        assert_eq!(fixture.controller.workspace.posts[0].id, "cached-root");
        fixture
            .controller
            .foreground_command(Command::OpenThread(
                EPOCH,
                intent,
                SOURCE.into(),
                ROOT.into(),
            ))
            .await;
        assert!(fixture.controller.workspace.selection.root.is_none());

        fixture.finish_backfill(held).await;
        fixture.assert_refreshed(intent);
        fixture.controller.resume_foreground_navigation();
        fixture.finish_selection(intent, SOURCE, Some(ROOT)).await;
        assert_eq!(fixture.controller.workspace.replies[0].id, "reply");
        fixture.next_click(TARGET).await;
    })
    .await
    .expect("thread and the next click must finish");
}

#[tokio::test]
async fn reconnect_reports_a_thread_evicted_from_the_refreshed_timeline() {
    timeout(DEADLINE, async {
        let (mut fixture, held) = Reconnect::start().await;
        let intent = fixture.next_intent();
        let clicked = fixture.controller.workspace.posts[0].id.clone();
        assert_eq!(clicked, "cached-root");
        fixture
            .controller
            .foreground_command(Command::OpenThread(EPOCH, intent, SOURCE.into(), clicked))
            .await;

        fixture.finish_backfill(held).await;
        fixture.assert_refreshed(intent);
        assert_eq!(fixture.controller.workspace.posts[0].id, ROOT);
        fixture.controller.resume_foreground_navigation();

        let view = fixture.controller.foreground_snapshot();
        assert_eq!(view.intent, intent);
        assert_eq!(view.selection.room.as_deref(), Some(SOURCE));
        assert!(view.selection.root.is_none());
        assert_eq!(view.error, "This thread is no longer available.");
        assert!(fixture.controller.jobs.is_empty());

        fixture.next_click(TARGET).await;
        assert!(fixture.controller.foreground_snapshot().error.is_empty());
    })
    .await
    .expect("an evicted thread must leave the refreshed channel usable");
}

#[tokio::test]
async fn reconnect_opens_original_only_with_current_membership() {
    for allowed in [true, false] {
        timeout(DEADLINE, async {
            let (mut fixture, held) = Reconnect::start().await;
            let intent = fixture.next_intent();
            fixture
                .controller
                .foreground_command(Command::OpenOriginal(EPOCH, intent, ORIGINAL.into(), false))
                .await;
            assert!(fixture.controller.open_job.is_none());

            fixture.finish_backfill(held).await;
            fixture.assert_refreshed(intent);
            fixture.controller.resume_foreground_navigation();
            let original = accept_original(&fixture.server).await;
            answer_original(&fixture.server, original, &fixture.user, allowed).await;
            let job = fixture.controller.jobs.join_next().await.unwrap().unwrap();
            if allowed {
                assert!(matches!(&job, Job::Original(_, Ok(_))));
            } else {
                assert!(
                    matches!(&job, Job::OriginalMembershipMissing { room, team, .. } if room == TARGET && team == "alpha")
                );
            }
            fixture.controller.complete(job);
            let snapshot = fixture.controller.foreground_snapshot();
            assert_eq!(snapshot.intent, intent);
            if allowed {
                assert_eq!(snapshot.selection.room.as_deref(), Some(TARGET));
                assert_eq!(fixture.controller.active_context.as_deref(), Some(ORIGINAL));
                fixture.finish_favorites().await;
                fixture.next_click(SOURCE).await;
            } else {
                assert_eq!(snapshot.selection.room.as_deref(), Some(SOURCE));
                assert!(fixture.controller.active_context.is_none());
                assert_eq!(
                    fixture.controller.error,
                    "This message is no longer available to this account."
                );
                fixture.next_click(OTHER).await;
            }
        })
        .await
        .expect("original lookup and the next click must finish");
    }
}

#[tokio::test]
async fn followed_thread_click_from_before_revocation_does_not_read_original() {
    timeout(DEADLINE, async {
        const ROOT: &str = "cross-team-root";
        const ROOM: &str = "cross-team-room";
        const TEAM: &str = "beta";
        let (mut fixture, held) = Reconnect::start().await;
        let old_source = fixture.controller.workspace.selection.clone();
        assert_eq!(old_source.room.as_deref(), Some(SOURCE));

        // Apply the revoke before the old Followed Threads frame has been
        // replaced. The actor has already started loading the fallback room.
        fixture.controller.live_event(Some(LiveEvent::MembershipChanged(Some(SOURCE.into()))));
        drop(held);
        assert!(matches!(
            fixture.controller.jobs.join_next().await,
            Some(Err(error)) if error.is_cancelled()
        ));
        assert!(fixture.controller.denied.contains_key(SOURCE));
        let stale_intent = fixture.next_intent();
        fixture.controller.foreground_command(Command::OpenFollowedThread {
            epoch: EPOCH,
            intent: stale_intent,
            source: old_source.clone(),
            root: "stale-root".into(),
        }).await;
        fixture.finish_selection(stale_intent, TARGET, None).await;
        fixture.controller.resume_foreground_navigation();
        assert!(fixture.controller.jobs.is_empty(), "the stale click must not start a GET");
        assert!(fixture.controller.foreground_navigation.is_none());

        // The worker can also finish loading B before the delayed click
        // reaches it. The direct, ready path must settle the click as well.
        let stale_intent = fixture.next_intent();
        fixture.controller.foreground_command(Command::OpenFollowedThread {
            epoch: EPOCH,
            intent: stale_intent,
            source: old_source,
            root: "stale-root".into(),
        }).await;
        assert_eq!(fixture.controller.intent, stale_intent);
        assert!(fixture.controller.jobs.is_empty());

        let current = fixture.controller.foreground_snapshot();
        let intent = fixture.next_intent();
        fixture.controller.foreground_command(Command::OpenFollowedThread {
            epoch: EPOCH,
            intent,
            source: current.selection,
            root: ROOT.into(),
        }).await;
        let user = &fixture.user;
        let (first, path) = request(&fixture.server).await;
        assert_eq!(path, format!("/posts/{ROOT}"));
        let post = json!({"id": ROOT, "channel_id": ROOM, "user_id": user, "message": "other team", "create_at": 2});
        let room = json!({"id": ROOM, "name": ROOM, "display_name": ROOM, "team_id": TEAM, "type": "P"});
        reply_json(first, post.clone()).await;
        for _ in 0..8 {
            let (stream, path) = request(&fixture.server).await;
            let body = if path == format!("/channels/{ROOM}") {
                room.clone()
            } else if path.starts_with(&format!("/channels/{ROOM}/posts?")) {
                json!({})
            } else if path == format!("/posts/{ROOT}/thread") {
                post_list(&[(ROOT, "")], ROOM, user, "other team")
            } else if path == format!("/channels/{ROOM}/members/{user}") {
                json!({"channel_id": ROOM, "user_id": user})
            } else if path == "/users/me/teams" {
                json!([{"id": TEAM, "name": TEAM, "display_name": TEAM}])
            } else if path == "/users/me/channels" {
                json!([room])
            } else if path == format!("/users/me/teams/{TEAM}/channels/members") {
                json!([])
            } else {
                panic!("unexpected fixture request {path}");
            };
            reply_json(stream, body).await;
        }
        let job = fixture.controller.jobs.join_next().await.unwrap().unwrap();
        assert!(matches!(&job, Job::Original(_, Ok(_))));
        fixture.controller.complete(job);
        let visible = fixture.controller.foreground_snapshot();
        assert_eq!(visible.intent, intent);
        assert_eq!(visible.selection.team, TEAM);
        assert_eq!(visible.selection.room.as_deref(), Some(ROOM));
        assert_eq!(visible.selection.root.as_deref(), Some(ROOT));
    })
    .await
    .expect("only the current click must open the cross-team thread");
}

#[tokio::test]
async fn reconnect_ignores_navigation_from_another_activation() {
    timeout(DEADLINE, async {
        let (_server, client) = send_tests::logout_fixture(false).await;
        let (io_errors, failed_saves) = mpsc::unbounded_channel();
        let state = Box::new(HeldWorker {
            controller: Controller {
                client: Some(client),
                foreground: false,
                managed_runtime: true,
                epoch: EPOCH,
                io_errors,
                next_directory: Instant::now() + DEADLINE,
                ..Controller::default()
            },
            failed_saves,
            // A reactivated worker already owns its feed.
            activated_once: true,
            retained_reauth_generation: None,
            retained_selected_revision: None,
        });
        let (commands, requests) = mpsc::unbounded_channel();
        let (published, mut events) = mpsc::unbounded_channel();
        let task = tokio::spawn(super::run_worker(
            state,
            requests,
            |visit| *visit == 1,
            move |event| {
                assert!(published.send(event).is_ok());
            },
        ));
        let ports = ForegroundPorts::default();
        let navigation = ports.navigation.clone();
        let (reply, ready) = oneshot::channel();
        assert!(
            commands
                .send(WorkerCommand::Activate(1, ports, reply))
                .is_ok()
        );
        assert!(ready.await.unwrap());
        let Some(WorkerEvent::Snapshot(1, previous)) = events.recv().await else {
            panic!("expected the current activation's initial snapshot");
        };
        let intent = crate::next_navigation(&navigation);
        assert!(
            commands
                .send(WorkerCommand::Foreground(
                    2,
                    Command::OpenOriginal(EPOCH, intent, ORIGINAL.into(), false)
                ))
                .is_ok()
        );
        let (reply, fence) = oneshot::channel();
        assert!(commands.send(WorkerCommand::CheckDrafts(reply)).is_ok());
        let _ = fence.await.unwrap();
        assert!(
            events.try_recv().is_err(),
            "foreign activation changed the published intent"
        );

        let (reply, confirmation) = oneshot::channel();
        assert!(
            commands
                .send(WorkerCommand::Foreground(
                    1,
                    Command::CancelPendingNavigation {
                        epoch: EPOCH,
                        intent,
                        reply
                    }
                ))
                .is_ok()
        );
        assert!(confirmation.await.unwrap().is_none());
        let Some(WorkerEvent::Snapshot(1, current)) = events.recv().await else {
            panic!("expected the current activation to acknowledge its intent");
        };
        assert_eq!(current.intent, previous.intent + 1);
        assert_eq!(current.intent, intent);

        let (reply, stopped) = oneshot::channel();
        assert!(
            commands
                .send(WorkerCommand::Stop(ExitMode::Save, reply))
                .is_ok()
        );
        assert!(stopped.await.unwrap());
        assert!(matches!(task.await.unwrap(), WorkerExit::Stopped(true)));
    })
    .await
    .expect("worker must process the fence and the current activation");
}

struct Reconnect {
    server: TcpListener,
    controller: Controller,
    user: String,
    revision: u64,
}

impl Reconnect {
    async fn start() -> (Self, TcpStream) {
        let (server, client) = send_tests::logout_fixture(false).await;
        let user = client.me().id.clone();
        let mut controller = Controller {
            client: Some(client),
            managed_runtime: true,
            epoch: EPOCH,
            ..Controller::default()
        };
        controller.workspace.selection.team = TEAM.into();
        controller
            .workspace
            .replace_rooms([SOURCE, TARGET, OTHER].into_iter().map(room).collect());
        controller.workspace.select_room(Some(SOURCE.into()));
        controller.workspace.posts = vec![history_post("cached-root", 1, SOURCE)];
        controller.view_ready = Some(controller.workspace.selection.clone());
        assert!(controller.live_event(Some(LiveEvent::Connected)));
        assert!(!controller.foreground_ready());
        // Keep the independent directory poll out of the timeline fixture.
        controller.refresh_view();
        let (held, path) = request(&server).await;
        assert!(path.starts_with(&format!("/channels/{SOURCE}/posts?")));
        let revision = controller.view_revision;
        (
            Self {
                server,
                controller,
                user,
                revision,
            },
            held,
        )
    }

    fn next_intent(&self) -> u64 {
        crate::next_navigation(&self.controller.navigation)
    }

    async fn select(&mut self, epoch: u64, intent: u64, room: &str) {
        self.controller
            .foreground_command(Command::SelectRoom(epoch, intent, TEAM.into(), room.into()))
            .await;
    }

    async fn finish_backfill(&mut self, held: TcpStream) {
        reply_json(
            held,
            post_list(&[(ROOT, "")], SOURCE, &self.user, "backfill"),
        )
        .await;
        let (member, path) = request(&self.server).await;
        assert_eq!(path, format!("/channels/{SOURCE}/members/{}", self.user));
        reply_json(member, json!({"channel_id": SOURCE, "user_id": self.user})).await;
        let job = self.controller.jobs.join_next().await.unwrap().unwrap();
        assert!(matches!(&job, Job::View { posts: Ok(_), .. }));
        self.controller.complete(job);
        assert_eq!(self.controller.view_revision, self.revision);
    }

    fn assert_refreshed(&self, intent: u64) {
        assert!(self.controller.foreground_ready());
        assert_eq!(self.controller.intent, intent);
        assert_eq!(self.controller.workspace.posts[0].body, "backfill");
        assert_eq!(self.controller.view_revision, self.revision);
    }

    async fn finish_selection(&mut self, intent: u64, room: &str, root: Option<&str>) {
        assert_eq!(
            self.controller.workspace.selection.room.as_deref(),
            Some(room)
        );
        assert_eq!(self.controller.workspace.selection.root.as_deref(), root);
        let mut posts_seen = false;
        let mut member_seen = false;
        let mut thread_seen = false;
        for _ in 0..(2 + usize::from(root.is_some())) {
            let (stream, path) = request(&self.server).await;
            let body = if path.starts_with(&format!("/channels/{room}/posts?")) {
                assert!(!std::mem::replace(&mut posts_seen, true));
                let id = root.unwrap_or("visible-post");
                post_list(&[(id, "")], room, &self.user, "fresh selection")
            } else if path == format!("/channels/{room}/members/{}", self.user) {
                assert!(!std::mem::replace(&mut member_seen, true));
                json!({"channel_id": room, "user_id": self.user})
            } else if let Some(root) = root.filter(|root| path == format!("/posts/{root}/thread")) {
                assert!(!std::mem::replace(&mut thread_seen, true));
                post_list(&[(root, ""), ("reply", root)], room, &self.user, "thread")
            } else {
                panic!("unexpected fixture request {path}");
            };
            reply_json(stream, body).await;
        }
        assert!(posts_seen && member_seen && thread_seen == root.is_some());
        let job = self.controller.jobs.join_next().await.unwrap().unwrap();
        assert!(matches!(&job, Job::View { posts: Ok(_), .. }));
        self.controller.complete(job);
        assert!(self.controller.foreground_ready());
        let visible = self.controller.foreground_snapshot();
        assert_eq!(visible.intent, intent);
        assert_eq!(visible.selection.room.as_deref(), Some(room));
        assert_eq!(visible.selection.root.as_deref(), root);
        assert_eq!(self.controller.workspace.posts[0].body, "fresh selection");
    }

    async fn finish_favorites(&mut self) {
        let (stream, path) = request(&self.server).await;
        assert_eq!(
            path,
            format!("/users/{}/teams/{TEAM}/channels/categories", self.user)
        );
        reply_json(
            stream,
            json!({"categories": [{
                "user_id": self.user, "team_id": TEAM, "type": "favorites", "channel_ids": []
            }]}),
        )
        .await;
        let job = self.controller.jobs.join_next().await.unwrap().unwrap();
        self.controller.complete(job);
    }

    async fn next_click(&mut self, room: &str) {
        let intent = self.next_intent();
        self.select(EPOCH, intent, room).await;
        self.finish_selection(intent, room, None).await;
    }
}

fn room(id: &str) -> Room {
    Room {
        id: id.into(),
        name: id.into(),
        detail: String::new(),
        direct: false,
        unread: 0,
        mentions: 0,
        last_post_at: 0,
        team_id: TEAM.into(),
    }
}

async fn request(server: &TcpListener) -> (TcpStream, String) {
    let (mut stream, _) = server.accept().await.unwrap();
    let (head, _) = send_tests::request_with_headers(&mut stream).await;
    let path = head
        .strip_prefix("GET /chat/api/v4")
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    (stream, path.into())
}

fn post_list(entries: &[(&str, &str)], room: &str, user: &str, message: &str) -> Value {
    let order: Vec<_> = entries.iter().map(|(id, _)| *id).collect();
    let posts: serde_json::Map<_, _> = entries.iter().map(|(id, root)| {
        (id.to_string(), json!({
            "id": id, "root_id": root, "channel_id": room, "user_id": user, "message": message,
            "create_at": 2
        }))
    }).collect();
    json!({"order": order, "posts": posts})
}
