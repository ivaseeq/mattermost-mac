use super::*;
use crate::controller::{send_tests::request_with_headers, tests::directory_fixture};
use mm_client::LiveEvent;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
    time::timeout,
};

const MEMBERSHIP: &str = "/api/v4/channels/private/members/viewer";

fn joined(room: &str, team: &str) -> Option<LiveEvent> {
    Some(LiveEvent::MembershipAdded {
        room: room.into(),
        team: team.into(),
    })
}

async fn controller(listener: &TcpListener) -> Controller {
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let (client, ()) = tokio::join!(Client::resume(&url, "fixture"), async {
        let (conn, path, _) = request(listener).await;
        assert_eq!(path, "/api/v4/users/me");
        reply(conn, "200 OK", json!({"id":"viewer","username":"fixture"})).await;
    });
    let mut ctrl = Controller::default();
    ctrl.favorite_pending = true;
    ctrl.install_directory(directory_fixture("alpha", &["private", "neighbor"]));
    ctrl.client = Some(client.unwrap());
    ctrl
}

async fn mute_denial(ctrl: &mut Controller, listener: &TcpListener) -> Job {
    ctrl.workspace.select_room(Some("private".into()));
    ctrl.channels.view.page = Page::Info;
    ctrl.channels.scope = Some(ctrl.channel_scope(Page::Info));
    ctrl.channels.view.info = Some(ChannelInfo {
        name: "Private".into(),
        header: String::new(),
        purpose: String::new(),
        visibility: ChannelVisibility::Private,
        muted: Some(false),
    });
    ctrl.channel_action(
        ctrl.epoch,
        ctrl.intent,
        Action::SetMuted("private".into(), true),
    );
    let (mute, path, _) = request(listener).await;
    assert_eq!(path, MEMBERSHIP);
    ctrl.channel_action(ctrl.epoch, ctrl.intent, Action::Show(Page::Closed));
    ctrl.workspace.select_room(Some("neighbor".into()));
    reply(mute, "404 Not Found", json!({})).await;
    let job = ctrl.jobs.join_next().await.unwrap().unwrap();
    assert!(matches!(
        &job,
        Job::Channel(Completion::Write(_, _, Ok(Change::Muted(None))))
    ));
    job
}

async fn request(listener: &TcpListener) -> (TcpStream, String, String) {
    let (mut stream, _) = listener.accept().await.unwrap();
    let (headers, _) = request_with_headers(&mut stream).await;
    let mut first = headers.lines().next().unwrap().split_whitespace();
    assert_eq!(first.next(), Some("GET"));
    let path = first.next().unwrap().to_owned();
    (stream, path, headers)
}

async fn reply(mut stream: TcpStream, status: &str, body: Value) {
    let body = body.to_string();
    stream
        .write_all(
            format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
}

async fn serve_directory(listener: &TcpListener, includes_private: bool) {
    let channel = |id| json!({"id":id,"name":id,"display_name":id,"type":"P","team_id":"alpha"});
    let mut rooms = vec![channel("neighbor")];
    if includes_private {
        rooms.push(channel("private"));
    }
    let mut paths = Vec::new();
    for _ in 0..3 {
        let (conn, path, _) = request(listener).await;
        let body = match path.as_str() {
            "/api/v4/users/me/teams" => json!([
                {"id":"alpha","name":"alpha","display_name":"Alpha"},
                {"id":"beta","name":"beta","display_name":"Beta"}
            ]),
            "/api/v4/users/me/channels" => json!(rooms),
            "/api/v4/users/me/teams/alpha/channels/members" => json!([]),
            other => panic!("unexpected directory request {other}"),
        };
        assert!(!paths.contains(&path));
        paths.push(path);
        reply(conn, "200 OK", body).await;
    }
}

async fn directory(ctrl: &mut Controller, listener: &TcpListener, includes_private: bool) {
    ctrl.refresh_directory();
    serve_directory(listener, includes_private).await;
    let job = ctrl.jobs.join_next().await.unwrap().unwrap();
    assert!(matches!(&job, Job::Directory(_, _, Ok(_))));
    ctrl.complete(job);
}

#[tokio::test]
async fn fast_private_rejoin_requires_exact_membership_and_a_new_directory() {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Revoke {
        Never,
        BeforeProof,
        BeforeCatalog,
    }
    // Exercise a success, a fresh access denial, an invalid 200, and a newer
    // revocation while the independent membership GET is still in flight.
    for (status, user, room, revoke) in [
        ("200 OK", "viewer", "private", Revoke::Never),
        ("403 Forbidden", "viewer", "private", Revoke::Never),
        ("404 Not Found", "viewer", "private", Revoke::Never),
        (
            "503 Service Unavailable",
            "viewer",
            "private",
            Revoke::Never,
        ),
        ("200 OK", "other", "private", Revoke::Never),
        ("200 OK", "viewer", "neighbor", Revoke::Never),
        ("200 OK", "viewer", "private", Revoke::BeforeProof),
        ("200 OK", "viewer", "private", Revoke::BeforeCatalog),
    ] {
        timeout(Duration::from_secs(5), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut ctrl = controller(&listener).await;
            let job = mute_denial(&mut ctrl, &listener).await;
            ctrl.complete(job);
            assert_eq!(ctrl.channel_panel().page, Page::Closed);
            assert!(ctrl.denied.contains_key("private"));
            assert!(ctrl.channels.membership_rechecks.is_empty());

            // Every directory since the 404 includes the (now rejoined)
            // room. Ordinary invalidations must not probe or restore it.
            ctrl.live_event(Some(LiveEvent::RoomsChanged));
            directory(&mut ctrl, &listener, true).await;
            assert!(ctrl.workspace.rooms.iter().all(|row| row.id != "private"));
            ctrl.live_event(Some(LiveEvent::MembershipAdded {
                room: "private".into(),
                team: "beta".into(),
            }));
            ctrl.live_event(Some(LiveEvent::MembershipAdded {
                room: "neighbor".into(),
                team: "alpha".into(),
            }));
            assert!(ctrl.jobs.is_empty());
            let added = LiveEvent::MembershipAdded {
                room: "private".into(),
                team: "alpha".into(),
            };
            ctrl.live_event(Some(added.clone()));
            ctrl.live_event(Some(added));
            assert_eq!(
                ctrl.jobs.len(),
                1,
                "viewer rejoin must start one exact probe"
            );
            let (probe, path, headers) = request(&listener).await;
            assert_eq!(path, MEMBERSHIP);
            assert!(
                headers
                    .to_ascii_lowercase()
                    .contains("cache-control: no-cache, no-store")
            );
            assert!(ctrl.denied.contains_key("private"));
            // A catalog racing ahead of the proof must keep the row hidden.
            directory(&mut ctrl, &listener, true).await;
            assert!(ctrl.workspace.rooms.iter().all(|row| row.id != "private"));
            let previous_directory = ctrl.directory_id;
            if revoke == Revoke::BeforeProof {
                ctrl.live_event(Some(LiveEvent::MembershipChanged(Some("private".into()))));
            }
            reply(probe, status, json!({"channel_id":room,"user_id":user})).await;
            let job = ctrl.jobs.join_next().await.unwrap().unwrap();
            assert!(matches!(
                &job,
                Job::Channel(Completion::MembershipRechecked { .. })
            ));
            ctrl.complete(job);
            if revoke == Revoke::BeforeCatalog {
                ctrl.live_event(Some(LiveEvent::MembershipChanged(Some("private".into()))));
            }
            if status == "200 OK" && user == "viewer" && room == "private" {
                assert_ne!(ctrl.directory_id, previous_directory);
                ctrl.complete(Job::Directory(
                    ctrl.epoch,
                    previous_directory,
                    Ok(directory_fixture("alpha", &["neighbor", "private"])),
                ));
            }
            assert!(ctrl.denied.contains_key("private"));
            assert!(ctrl.workspace.rooms.iter().all(|row| row.id != "private"));
            directory(&mut ctrl, &listener, true).await;
            assert_eq!(
                ctrl.workspace.rooms.iter().any(|row| row.id == "private"),
                status == "200 OK"
                    && user == "viewer"
                    && room == "private"
                    && revoke == Revoke::Never
            );
            assert_eq!(ctrl.workspace.selection.room.as_deref(), Some("neighbor"));
            assert_eq!(ctrl.channel_panel().page, Page::Closed);
            assert!(ctrl.jobs.is_empty());
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn rejoin_before_a_queued_denial_rechecks_only_the_matching_room_and_team() {
    for (room, team, event_first, recheck) in [
        ("private", "alpha", false, true),
        ("private", "beta", false, false),
        ("neighbor", "alpha", false, false),
        ("private", "alpha", true, false),
    ] {
        timeout(Duration::from_secs(5), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut ctrl = controller(&listener).await;
            if event_first {
                ctrl.live_event(joined(room, team));
            }
            let queued = mute_denial(&mut ctrl, &listener).await;
            if !event_first {
                ctrl.live_event(joined(room, team));
            }
            assert!(ctrl.jobs.is_empty());
            assert!(!ctrl.denied.contains_key("private"));
            ctrl.complete(queued);
            assert!(ctrl.denied.contains_key("private"));
            assert_eq!(
                ctrl.jobs.len(),
                usize::from(recheck),
                "only a newer self-add for the same room and team can recheck this denial"
            );
            if recheck {
                let (probe, path, _) = request(&listener).await;
                assert_eq!(path, MEMBERSHIP);
                reply(
                    probe,
                    "200 OK",
                    json!({"channel_id":"private","user_id":"viewer"}),
                )
                .await;
                let confirmed = ctrl.jobs.join_next().await.unwrap().unwrap();
                ctrl.complete(confirmed);
                assert!(ctrl.denied.contains_key("private"));
            }
            directory(&mut ctrl, &listener, true).await;
            assert_eq!(
                ctrl.workspace.rooms.iter().any(|row| row.id == "private"),
                recheck
            );
            assert_eq!(ctrl.channel_panel().page, Page::Closed);
            assert_eq!(ctrl.workspace.selection.room.as_deref(), Some("neighbor"));
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn rejoin_before_a_queued_info_denial_rechecks_after_the_panel_closes() {
    timeout(Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut ctrl = controller(&listener).await;
        ctrl.channel_action(ctrl.epoch, ctrl.intent, Action::Show(Page::Info));
        let (metadata, path, _) = request(&listener).await;
        assert_eq!(path, "/api/v4/channels/private");
        reply(
            metadata,
            "200 OK",
            json!({"id":"private","team_id":"alpha","type":"P","name":"private","display_name":"Private"}),
        )
        .await;
        let (posts, path, _) = request(&listener).await;
        assert_eq!(path, "/api/v4/channels/private/posts?per_page=1&skipFetchThreads=true");
        reply(posts, "200 OK", json!({})).await;
        let (member, path, _) = request(&listener).await;
        assert_eq!(path, MEMBERSHIP);
        reply(member, "404 Not Found", json!({})).await;
        let queued = ctrl.jobs.join_next().await.unwrap().unwrap();
        assert!(matches!(
            &queued,
            Job::Channel(Completion::Read(_, _, _, Ok(Results::Info(None))))
        ));
        ctrl.channel_action(ctrl.epoch, ctrl.intent, Action::Show(Page::Closed));
        ctrl.workspace.select_room(Some("neighbor".into()));
        ctrl.live_event(joined("private", "alpha"));
        assert!(ctrl.jobs.is_empty());
        ctrl.complete(queued);
        assert!(ctrl.denied.contains_key("private"));
        assert_eq!(ctrl.jobs.len(), 1);
        let (probe, path, _) = request(&listener).await;
        assert_eq!(path, MEMBERSHIP);
        reply(
            probe,
            "200 OK",
            json!({"channel_id":"private","user_id":"viewer"}),
        )
        .await;
        let verified = ctrl.jobs.join_next().await.unwrap().unwrap();
        ctrl.complete(verified);
        assert!(ctrl.denied.contains_key("private"));
        directory(&mut ctrl, &listener, true).await;
        assert!(ctrl.workspace.rooms.iter().any(|row| row.id == "private"));
        assert_eq!(ctrl.channel_panel().page, Page::Closed);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn rejoin_before_a_queued_history_denial_uses_the_same_membership_proof() {
    timeout(Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut ctrl = controller(&listener).await;
        ctrl.workspace.select_room(Some("neighbor".into()));
        ctrl.open_history(
            ctrl.intent,
            crate::navigation_history::Address {
                team: "alpha".into(),
                room: "private".into(),
                thread: None,
                context: None,
            },
            None,
        );
        serve_directory(&listener, true).await;
        let (posts, path, _) = request(&listener).await;
        assert!(path.starts_with("/api/v4/channels/private/posts?"));
        reply(posts, "404 Not Found", json!({})).await;
        let queued = ctrl.jobs.join_next().await.unwrap().unwrap();
        assert!(matches!(&queued, Job::History(_)));
        ctrl.live_event(joined("private", "alpha"));
        assert!(ctrl.jobs.is_empty());
        ctrl.complete(queued);
        assert!(ctrl.denied.contains_key("private"));
        assert_eq!(
            ctrl.jobs.len(),
            1,
            "old history denial needs the same exact probe"
        );
        let (probe, path, _) = request(&listener).await;
        assert_eq!(path, MEMBERSHIP);
        reply(
            probe,
            "200 OK",
            json!({"channel_id":"private","user_id":"viewer"}),
        )
        .await;
        let confirmed = ctrl.jobs.join_next().await.unwrap().unwrap();
        ctrl.complete(confirmed);
        assert!(ctrl.denied.contains_key("private"));
        directory(&mut ctrl, &listener, true).await;
        assert!(ctrl.workspace.rooms.iter().any(|row| row.id == "private"));
        assert_eq!(ctrl.workspace.selection.room.as_deref(), Some("neighbor"));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn joining_another_channel_keeps_a_queued_successful_history_route() {
    timeout(Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut ctrl = controller(&listener).await;
        let address = crate::navigation_history::Address {
            team: "alpha".into(),
            room: "neighbor".into(),
            thread: None,
            context: None,
        };
        ctrl.open_history(ctrl.intent, address.clone(), None);
        serve_directory(&listener, true).await;
        let (posts, path, _) = request(&listener).await;
        assert!(path.starts_with("/api/v4/channels/neighbor/posts?"));
        reply(posts, "200 OK", json!({"order":[],"posts":{}})).await;
        let (member, path, _) = request(&listener).await;
        assert_eq!(path, "/api/v4/channels/neighbor/members/viewer");
        reply(
            member,
            "200 OK",
            json!({"channel_id":"neighbor","user_id":"viewer"}),
        )
        .await;
        let queued = ctrl.jobs.join_next().await.unwrap().unwrap();
        assert!(matches!(&queued, Job::History(_)));
        let revision = ctrl.membership_revision;
        ctrl.live_event(joined("private", "alpha"));
        ctrl.complete(queued);
        assert_eq!(ctrl.history_address(), Some(address));
        assert_eq!(ctrl.membership_revision, revision);
        assert!(ctrl.jobs.is_empty());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn transient_rejoin_retries_once_after_cooldown_and_a_new_matching_directory() {
    for retry_status in ["200 OK", "503 Service Unavailable"] {
        timeout(Duration::from_secs(5), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut ctrl = controller(&listener).await;
            let job = mute_denial(&mut ctrl, &listener).await;
            ctrl.complete(job);
            ctrl.live_event(joined("private", "alpha"));
            let (probe, path, _) = request(&listener).await;
            assert_eq!(path, MEMBERSHIP);
            reply(probe, "503 Service Unavailable", json!({})).await;
            let failed = ctrl.jobs.join_next().await.unwrap().unwrap();
            ctrl.complete(failed);
            assert!(ctrl.denied.contains_key("private"));
            let Some(MembershipRecheck::Retry { .. }) =
                ctrl.channels.membership_rechecks.get("private")
            else {
                panic!("a temporary rejoin failure must leave an eligible retry");
            };
            ctrl.live_event(joined("private", "alpha"));
            directory(&mut ctrl, &listener, true).await;
            assert!(
                ctrl.jobs.is_empty(),
                "a duplicate signal or early directory cannot skip the cooldown"
            );
            let Some(MembershipRecheck::Retry { not_before, .. }) =
                ctrl.channels.membership_rechecks.get_mut("private")
            else {
                panic!("the early directory must preserve the retry");
            };
            *not_before = Instant::now();
            ctrl.apply_directory_membership("beta", &directory_fixture("beta", &["private"]).rooms);
            assert!(ctrl.jobs.is_empty());
            directory(&mut ctrl, &listener, false).await;
            assert!(ctrl.denied.contains_key("private"));
            assert!(ctrl.jobs.is_empty());
            directory(&mut ctrl, &listener, true).await;
            assert!(ctrl.denied.contains_key("private"));
            let (probe, path, _) = request(&listener).await;
            assert_eq!(path, MEMBERSHIP);
            reply(
                probe,
                retry_status,
                json!({"channel_id":"private","user_id":"viewer"}),
            )
            .await;
            let retried = ctrl.jobs.join_next().await.unwrap().unwrap();
            ctrl.complete(retried);
            assert!(ctrl.denied.contains_key("private"));
            directory(&mut ctrl, &listener, true).await;
            assert_eq!(
                ctrl.workspace.rooms.iter().any(|row| row.id == "private"),
                retry_status == "200 OK"
            );
            assert_eq!(
                ctrl.channels.membership_rechecks.get("private").copied(),
                (retry_status != "200 OK").then_some(MembershipRecheck::Rejected)
            );
            assert!(ctrl.jobs.is_empty());
        })
        .await
        .unwrap();
    }
}
