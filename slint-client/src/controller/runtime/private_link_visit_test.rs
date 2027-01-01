use super::{Client, Command, Controller, ForegroundPorts, Ordering};
use crate::controller::{
    Draft, Job, VisibleRoom,
    cancel_navigation_test::{answer_original, reply_json},
    send_tests::{WAIT, request_with_headers},
    tests::history_post,
};
use serde_json::json;
use std::{io::ErrorKind, time::Duration};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
    time::{Instant, timeout},
};

const SOURCE: &str = "source";
const PRIVATE_POST: &str = "target-post";
const LINK: &str = "/chat/api/v4/posts/target-post";
const TARGET: &str = "target-room";
const MEMBER_A: &str = "/chat/api/v4/channels/target-room/members/user-a";

async fn accept(server: &TcpListener, path: &str, token: &str) -> TcpStream {
    let (stream, target) = request(server, token).await;
    assert_eq!(target, path);
    stream
}

async fn request(server: &TcpListener, token: &str) -> (TcpStream, String) {
    let (mut stream, _) = server.accept().await.unwrap();
    let (headers, _) = request_with_headers(&mut stream).await;
    let line = headers.lines().next().unwrap();
    let target = line
        .strip_prefix("GET ")
        .unwrap()
        .strip_suffix(" HTTP/1.1")
        .unwrap();
    assert_eq!(
        headers.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("authorization")
                .then(|| value.trim())
        }),
        Some(format!("Bearer {token}").as_str())
    );
    (stream, target.into())
}

async fn session(server: &TcpListener, origin: &str, token: &str, user: &str) -> Client {
    let (client, ()) = tokio::join!(Client::resume(origin, token), async {
        let stream = accept(server, "/chat/api/v4/users/me", token).await;
        reply_json(stream, json!({"id": user, "username": user})).await;
    });
    client.unwrap()
}

fn attach_ready_visit(controller: &mut Controller, client: Client, body: &str) -> ForegroundPorts {
    let ports = ForegroundPorts::default();
    // Exercise the real visit boundary, then supply a confirmed public frame.
    // The test drives link REST directly, independently of directory refresh.
    assert!(controller.client.is_none());
    controller.attach_foreground(ports.clone());
    controller.client = Some(client);
    controller.awaiting_foreground_directory = false;
    controller.workspace.selection.team = "alpha".into();
    controller.workspace.select_room(Some(SOURCE.into()));
    controller.workspace.posts = vec![history_post(body, 1, SOURCE)];
    controller.view_ready = Some(controller.workspace.selection.clone());
    assert!(controller.foreground_ready());
    ports
}

async fn confirm_a_favorites(server: &TcpListener, a: &mut Controller) {
    let stream = accept(
        server,
        "/chat/api/v4/users/user-a/teams/alpha/channels/categories",
        "fixture-a",
    )
    .await;
    let order = ["favorites", "channels", "direct_messages"];
    let categories: Vec<_> = order
        .iter()
        .map(|kind| {
            json!({
                "id": kind, "type": kind, "display_name": kind,
                "user_id": "user-a", "team_id": "alpha",
                "sorting": "manual", "muted": false, "collapsed": false,
                "channel_ids": if *kind == "channels" { vec![SOURCE, "target-room"] } else { vec![] }
            })
        })
        .collect();
    reply_json(stream, json!({"order":order,"categories":categories})).await;
    let favorites = a.jobs.join_next().await.unwrap().unwrap();
    let Job::Favorites(_, _, _, result) = &favorites else {
        panic!("expected A's Favorites completion");
    };
    assert!(
        matches!(result, Ok(ids) if ids.is_empty()),
        "A's Favorites fixture returned {result:?}"
    );
    a.complete(favorites);
}

async fn confirm_returned_directory(server: &TcpListener, a: &mut Controller) -> ForegroundPorts {
    const TOKEN: &str = "fixture-a";
    let ports = ForegroundPorts::default();
    a.attach_foreground(ports.clone());
    assert!(!a.foreground_ready());
    let teams = accept(server, "/chat/api/v4/users/me/teams", TOKEN).await;
    reply_json(
        teams,
        json!([{"id":"alpha","name":"alpha","display_name":"Alpha"}]),
    )
    .await;
    let mut routes = std::collections::BTreeMap::from([
        (
            "/chat/api/v4/users/me/channels",
            json!([
                {"id":SOURCE,"name":SOURCE,"display_name":SOURCE,"team_id":"alpha","type":"O"},
                {"id":"target-room","name":"private","display_name":"Private","team_id":"alpha","type":"P"}
            ]),
        ),
        (
            "/chat/api/v4/users/me/teams/alpha/channels/members",
            json!([]),
        ),
    ]);
    for _ in 0..2 {
        let (stream, path) = request(server, TOKEN).await;
        reply_json(
            stream,
            routes.remove(path.as_str()).expect("A2 directory route"),
        )
        .await;
    }
    let directory = a.jobs.join_next().await.unwrap().unwrap();
    assert!(matches!(&directory, Job::Directory(_, _, Ok(_))));
    a.complete(directory);
    confirm_a_favorites(server, a).await;
    assert!(a.workspace.teams.iter().any(|team| team.id == "alpha"));
    assert!(
        a.workspace
            .rooms
            .iter()
            .any(|room| room.id == "target-room")
    );

    a.refresh_view();
    let (history, path) = request(server, TOKEN).await;
    assert!(path.starts_with("/chat/api/v4/channels/source/posts?"));
    reply_json(history, json!({
        "order":["public-a"], "posts":{"public-a":{
            "id":"public-a","channel_id":SOURCE,"user_id":"user-a","message":"A public","create_at":1
        }}
    })).await;
    let membership = accept(server, "/chat/api/v4/channels/source/members/user-a", TOKEN).await;
    reply_json(membership, json!({"channel_id":SOURCE,"user_id":"user-a"})).await;
    let confirmed = a.jobs.join_next().await.unwrap().unwrap();
    assert!(matches!(&confirmed, Job::View { posts: Ok(_), .. }));
    a.complete(confirmed);
    assert!(a.foreground_ready());
    ports
}

fn assert_no_link_effect(controller: &mut Controller, public_post: &str) {
    let view = controller.foreground_snapshot();
    assert_eq!(view.selection.room.as_deref(), Some(SOURCE));
    assert_eq!(view.posts.len(), 1);
    assert_eq!(view.posts[0].body, public_post);
    assert!(view.replies.is_empty() && view.thread_parent.is_none());
    assert!(controller.active_context.is_none());
    // Supply a readable sample for the private target. It must not be used
    // while the only current route and post are the public ones.
    let now = Instant::now();
    let mut private = view.selection.clone();
    private.room(Some("target-room".into()));
    *controller.visibility.lock().unwrap() = Some(VisibleRoom {
        epoch: view.epoch,
        intent: view.intent,
        selection: private,
        latest_post: PRIVATE_POST.into(),
        since: now - Duration::from_secs(2),
        sampled: now,
    });
    controller.maybe_mark_read(now);
    assert!(controller.mark_read.is_none());
    assert!(controller.receipt_job.is_none());
    assert!(
        controller.jobs.is_empty(),
        "a stale link queued more network work"
    );
}

#[tokio::test]
async fn stale_private_link_cannot_publish_across_same_installation_visits() {
    timeout(WAIT * 2, async {
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}/chat", server.local_addr().unwrap());
        let client_a = session(&server, &origin, "fixture-a", "user-a").await;
        let client_b = session(&server, &origin, "fixture-b", "user-b").await;
        assert_eq!(client_a.server(), client_b.server());
        assert_ne!(client_a.me().id, client_b.me().id);

        let mut a = Controller { managed_runtime: true, epoch: 5, ..Controller::default() };
        let mut b = Controller { managed_runtime: true, epoch: 5, ..Controller::default() };
        let a1 = attach_ready_visit(&mut a, client_a.clone(), "A public");
        let intent = crate::next_navigation(&a1.navigation);
        a.foreground_command(Command::OpenOriginal(a.epoch, intent, PRIVATE_POST.into(), false)).await;
        let held = accept(&server, LINK, "fixture-a").await;
        answer_original(&server, held, &client_a.me().id, true).await;
        // Hold the successful completion at the actor boundary, beyond the
        // point where aborting the network request would protect a new visit.
        let late = a.jobs.join_next().await.unwrap().unwrap();
        let Job::Original(original, Ok(result)) = &late else {
            panic!("A's private link must produce a successful completion");
        };
        assert_eq!(a.intent, 1);
        assert_eq!(original.intent, 2);
        let old_generation = original.foreground_generation;
        let old_membership = original.membership;
        assert_eq!(result.1.post.channel_id, "target-room");
        assert_eq!(result.1.post.body, "target");
        a.detach_foreground().await;
        assert!(a1.visibility.lock().unwrap().is_none());

        let b1 = attach_ready_visit(&mut b, client_b, "B public");
        let b_intent = crate::next_navigation(&b1.navigation);
        assert_eq!(b_intent, intent, "different accounts can reuse intent numbers");
        b.foreground_command(Command::OpenOriginal(b.epoch, b_intent, PRIVATE_POST.into(), false)).await;
        let mut denied = accept(&server, LINK, "fixture-b").await;
        denied.write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
            .await.unwrap();
        let result = b.jobs.join_next().await.unwrap().unwrap();
        assert!(matches!(&result, Job::Original(_, Err(_))));
        b.complete(result);
        assert_eq!(b.foreground_snapshot().error, "This message is no longer available to this account.");
        assert_no_link_effect(&mut b, "B public");
        b.detach_foreground().await;
        assert!(b1.visibility.lock().unwrap().is_none());

        let a2 = confirm_returned_directory(&server, &mut a).await;
        assert_eq!(a.epoch, 5);
        assert_eq!(a.intent, intent);
        assert_eq!(a2.navigation.load(Ordering::Acquire), intent);
        assert!(a.jobs.is_empty(), "A2 has no pending directory or history work");
        assert_ne!(a.receipt_generation, old_generation);
        assert_ne!(a.membership_revision, old_membership);
        let destination = a.workspace.selection.destination(false).unwrap();
        a.foreground_command(Command::Edit(a.epoch, destination, Draft {
            edit: 1, text: "A2 edit".into(),
        })).await;
        assert_eq!(a.foreground_snapshot().draft.text, "A2 edit");
        a.complete(late);
        if a.open_job.is_some() {
            let _unexpected = accept(&server, LINK, "fixture-a").await;
            panic!("the late A1 completion retried the private link in A2");
        }
        assert_no_link_effect(&mut a, "A public");
        assert_eq!(a.foreground_snapshot().draft.text, "A2 edit");
        assert!(b1.visibility.lock().unwrap().is_none());

        let fresh_intent = crate::next_navigation(&a2.navigation);
        a.foreground_command(Command::OpenOriginal(a.epoch, fresh_intent, PRIVATE_POST.into(), false)).await;
        let first = accept(&server, LINK, "fixture-a").await;
        answer_original(&server, first, &client_a.me().id, true).await;
        let first = a.jobs.join_next().await.unwrap().unwrap();
        let Job::Original(request, Ok(_)) = &first else {
            panic!("A2's fresh request must succeed before the access revision changes");
        };
        assert_eq!(request.foreground_generation, a.receipt_generation);
        let membership = a.membership_revision;
        assert_eq!(request.membership, membership);
        a.advance_membership_revision();
        assert_ne!(a.membership_revision, membership);
        assert_eq!(request.foreground_generation, a.receipt_generation);
        a.complete(first);
        assert!(a.open_job.is_some(), "a current visit must retry after an access revision change");
        assert!(a.active_context.is_none());
        assert_eq!(a.foreground_snapshot().selection.room.as_deref(), Some(SOURCE));

        let retry = accept(&server, LINK, "fixture-a").await;
        answer_original(&server, retry, &client_a.me().id, true).await;
        let retry = a.jobs.join_next().await.unwrap().unwrap();
        let Job::Original(request, Ok(_)) = &retry else {
            panic!("A2's recheck must succeed");
        };
        assert!(request.retried);
        assert_eq!(request.foreground_generation, a.receipt_generation);
        assert_eq!(request.membership, a.membership_revision);
        a.complete(retry);

        confirm_a_favorites(&server, &mut a).await;
        let view = a.foreground_snapshot();
        assert_eq!(view.intent, fresh_intent);
        assert_eq!(view.selection.room.as_deref(), Some("target-room"));
        assert_eq!(a.active_context.as_deref(), Some(PRIVATE_POST));
        assert!(view.posts.iter().any(|post| post.body == "target"));
        assert!(a.jobs.is_empty());
        assert!(matches!(server.into_std().unwrap().accept(), Err(error) if error.kind() == ErrorKind::WouldBlock));
    })
    .await
    .expect("private-link visit sequence timed out");
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LateDenial {
    Intent,
    Visit,
    Rejoin,
    NewEpoch,
    MissingPost,
    MissingChannel,
    MissingHistory,
    MismatchedChannel,
}

#[tokio::test]
async fn late_original_membership_denial_stays_with_its_session() {
    for case in [
        LateDenial::Intent,
        LateDenial::Visit,
        LateDenial::Rejoin,
        LateDenial::NewEpoch,
        LateDenial::MissingPost,
        LateDenial::MissingChannel,
        LateDenial::MissingHistory,
        LateDenial::MismatchedChannel,
    ] {
        timeout(WAIT * 2, exercise_late_denial(case))
            .await
            .unwrap_or_else(|_| panic!("late denial timed out: {case:?}"));
    }
}

#[tokio::test]
async fn offscreen_rejoin_recovers_after_late_original_membership_denial() {
    for allowed in [true, false] {
        timeout(WAIT * 2, exercise_offscreen_rejoin(allowed))
            .await
            .expect("offscreen rejoin must finish");
    }
}

async fn exercise_offscreen_rejoin(allowed: bool) {
    use crate::controller::{channel_directory::MembershipRecheck, tests::directory_fixture};
    use mm_client::LiveEvent;

    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}/chat", server.local_addr().unwrap());
    let client = session(&server, &origin, "fixture-a", "user-a").await;
    let mut a = Controller {
        managed_runtime: true,
        ..Controller::default()
    };
    let ports = attach_ready_visit(&mut a, client, "A public");
    // Visiting the beta directory records T as known. Publishing alpha's
    // directory replaces the sidebar while T remains known to this session.
    let beta = directory_fixture("beta", &[TARGET]);
    let alpha = directory_fixture("alpha", &[SOURCE, "neighbor"]);
    a.workspace.replace_rooms(beta.rooms);
    a.workspace.replace_rooms(alpha.rooms);
    assert!(a.workspace.known_rooms.contains(TARGET));
    assert!(a.workspace.rooms.iter().all(|room| room.id != TARGET));

    let intent = crate::next_navigation(&ports.navigation);
    let epoch = a.epoch;
    a.foreground_command(Command::OpenOriginal(
        epoch,
        intent,
        PRIVATE_POST.into(),
        false,
    ))
    .await;
    let link = accept(&server, LINK, "fixture-a").await;
    answer_cross_team_original(&server, link, LateDenial::Rejoin).await;
    let late = a.jobs.join_next().await.unwrap().unwrap();

    a.live_event(Some(LiveEvent::MembershipChanged(Some(TARGET.into()))));
    let denied_by_ws = a.denied.get(TARGET).cloned().expect("WS must deny T");
    let revoked_revision = a.membership_revision;
    a.live_event(Some(LiveEvent::MembershipAdded {
        room: TARGET.into(),
        team: "beta".into(),
    }));
    assert_eq!(a.membership_revision, revoked_revision);
    let earlier_probe = if a.jobs.is_empty() {
        None
    } else {
        Some(accept(&server, MEMBER_A, "fixture-a").await)
    };
    a.complete(late);
    assert_eq!(
        a.denied.get(TARGET).map(String::as_str),
        Some("beta"),
        "exact channel metadata must correct the existing denial"
    );
    assert!(
        denied_by_ws.is_empty(),
        "WS may not infer an offscreen room's team"
    );
    assert!(matches!(
        a.channels.membership_rechecks.get(TARGET),
        Some(MembershipRecheck::Rejoining { .. })
    ));
    assert_eq!(a.workspace.selection.team, "alpha");
    assert!(a.active_context.is_none());

    let beta = directory_fixture("beta", &[TARGET]);
    let early_directory = a.directory_id;
    a.apply_directory_membership("beta", &beta.rooms);
    assert!(
        a.denied.contains_key(TARGET),
        "a directory cannot stand in for proof"
    );
    if let Some(probe) = earlier_probe {
        reply_json(probe, json!({"channel_id":TARGET,"user_id":"user-a"})).await;
        let earlier = a.jobs.join_next().await.unwrap().unwrap();
        a.complete(earlier);
        assert!(matches!(
            a.channels.membership_rechecks.get(TARGET),
            Some(MembershipRecheck::Rejoining { .. })
        ));
    }
    let probe = accept(&server, MEMBER_A, "fixture-a").await;
    if allowed {
        reply_json(probe, json!({"channel_id":TARGET,"user_id":"user-a"})).await;
    } else {
        reply_not_found(probe).await;
    }
    let proof = a.jobs.join_next().await.unwrap().unwrap();
    a.complete(proof);
    assert!(
        a.denied.contains_key(TARGET),
        "proof alone cannot publish the room"
    );
    a.apply_directory_membership("alpha", &[]);
    a.apply_directory_membership("beta", &[]);
    assert!(
        a.denied.contains_key(TARGET),
        "an unrelated or incomplete directory cannot restore T"
    );
    assert!(a.workspace.rooms.iter().any(|room| room.id == "neighbor"));
    assert!(!a.denied.contains_key("neighbor"));
    assert_no_link_effect(&mut a, "A public");
    if allowed {
        assert_ne!(a.directory_id, early_directory);
        a.complete(Job::Directory(epoch, early_directory, Ok(beta)));
        assert!(
            a.denied.contains_key(TARGET),
            "a pre-proof directory must be discarded"
        );
        let fresh = directory_fixture("beta", &[SOURCE, TARGET]);
        a.complete(Job::Directory(epoch, a.directory_id, Ok(fresh)));
        assert!(!a.denied.contains_key(TARGET));
        assert!(a.workspace.rooms.iter().any(|room| room.id == TARGET));
        assert_eq!(a.workspace.selection.room.as_deref(), Some(SOURCE));
        assert!(a.active_context.is_none());
    } else {
        a.apply_directory_membership("beta", &beta.rooms);
        assert!(
            a.denied.contains_key(TARGET),
            "a failed proof cannot be overridden by a catalog"
        );
        assert!(a.jobs.is_empty());
    }
}

async fn exercise_late_denial(case: LateDenial) {
    use crate::controller::{channel_directory::MembershipRecheck, tests::directory_fixture};
    use mm_client::LiveEvent;

    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}/chat", server.local_addr().unwrap());
    let client_a = session(&server, &origin, "fixture-a", "user-a").await;
    let client_b = session(&server, &origin, "fixture-b", "user-b").await;
    let mut a = Controller {
        managed_runtime: true,
        ..Controller::default()
    };
    let mut b = Controller {
        managed_runtime: true,
        ..Controller::default()
    };
    let a1 = attach_ready_visit(&mut a, client_a.clone(), "A public");
    attach_ready_visit(&mut b, client_b, "B public");
    a.workspace.rooms = directory_fixture("alpha", &[SOURCE, TARGET]).rooms;
    b.workspace.rooms = a.workspace.rooms.clone();

    let intent = crate::next_navigation(&a1.navigation);
    let epoch = a.epoch;
    a.foreground_command(Command::OpenOriginal(
        epoch,
        intent,
        PRIVATE_POST.into(),
        false,
    ))
    .await;
    let held = accept(&server, LINK, "fixture-a").await;
    match case {
        LateDenial::MissingPost => reply_not_found(held).await,
        LateDenial::Rejoin
        | LateDenial::MissingChannel
        | LateDenial::MissingHistory
        | LateDenial::MismatchedChannel => answer_cross_team_original(&server, held, case).await,
        _ => answer_original(&server, held, &client_a.me().id, false).await,
    }
    let late = a.jobs.join_next().await.unwrap().unwrap();

    match case {
        LateDenial::Visit => {
            a.detach_foreground().await;
            let a2 = confirm_returned_directory(&server, &mut a).await;
            assert_eq!(a2.navigation.load(Ordering::Acquire), intent);
            assert_eq!(a.epoch, epoch);
        }
        LateDenial::NewEpoch => {
            assert_ne!(a.begin_auth("Signing in…"), epoch);
            attach_ready_visit(&mut a, client_a, "A public");
            a.workspace.rooms = directory_fixture("alpha", &[SOURCE, TARGET]).rooms;
        }
        LateDenial::Intent | LateDenial::Rejoin => {
            let newer = crate::next_navigation(&a1.navigation);
            assert!(a.cancel_pending_navigation(epoch, newer));
            if case == LateDenial::Rejoin {
                let revision = a.membership_revision;
                a.live_event(Some(LiveEvent::MembershipAdded {
                    room: TARGET.into(),
                    team: "beta".into(),
                }));
                assert_eq!(a.membership_revision, revision);
            }
        }
        LateDenial::MissingPost
        | LateDenial::MissingChannel
        | LateDenial::MissingHistory
        | LateDenial::MismatchedChannel => {}
    }

    let before = a.foreground_snapshot();
    assert!(a.workspace.rooms.iter().any(|room| room.id == TARGET));
    a.complete(late);

    let denied = matches!(
        case,
        LateDenial::Intent | LateDenial::Visit | LateDenial::Rejoin
    );
    assert_eq!(a.denied.contains_key(TARGET), denied, "{case:?}");
    assert_eq!(
        a.workspace.rooms.iter().any(|room| room.id == TARGET),
        !denied,
        "{case:?}"
    );
    let view = a.foreground_snapshot();
    assert_eq!(view.selection, before.selection);
    assert_eq!(view.posts[0].body, "A public");
    assert!(a.active_context.is_none() && a.open_job.is_none());
    if matches!(
        case,
        LateDenial::MissingPost
            | LateDenial::MissingChannel
            | LateDenial::MissingHistory
            | LateDenial::MismatchedChannel
    ) {
        assert_eq!(view.intent, intent);
        assert_eq!(
            a.error,
            "This message is no longer available to this account."
        );
    } else {
        assert_eq!(view.intent, before.intent);
        assert_eq!(a.error, before.error);
    }

    if matches!(case, LateDenial::Visit | LateDenial::Rejoin) {
        if case == LateDenial::Rejoin {
            assert_eq!(a.workspace.selection.team, "alpha");
            assert_eq!(a.denied.get(TARGET).map(String::as_str), Some("beta"));
        }
        let pending = a.channels.membership_rechecks.get(TARGET);
        match case {
            LateDenial::Visit => assert!(matches!(pending, Some(MembershipRecheck::Pending(_)))),
            LateDenial::Rejoin => assert!(matches!(
                pending,
                Some(MembershipRecheck::Rejoining { retried: false, .. })
            )),
            _ => unreachable!(),
        }
        let probe = accept(&server, MEMBER_A, "fixture-a").await;
        reply_json(probe, json!({"channel_id":TARGET,"user_id":"user-a"})).await;
        let probe = a.jobs.join_next().await.unwrap().unwrap();
        a.complete(probe);
        assert_eq!(
            a.channels.membership_rechecks.get(TARGET),
            Some(&MembershipRecheck::Verified)
        );
        assert!(
            a.denied.contains_key(TARGET),
            "proof alone must not publish the revoked room"
        );
        if case == LateDenial::Rejoin {
            a.apply_directory_membership("alpha", &[]);
            assert!(a.denied.contains_key(TARGET));
            let beta = directory_fixture("beta", &[TARGET]);
            a.apply_directory_membership("beta", &beta.rooms);
            assert!(!a.denied.contains_key(TARGET));
        }
    }

    assert_no_link_effect(&mut a, "A public");
    assert_no_link_effect(&mut b, "B public");
    assert!(!b.denied.contains_key(TARGET));
    assert!(b.workspace.rooms.iter().any(|room| room.id == TARGET));
    assert!(
        matches!(server.into_std().unwrap().accept(), Err(error) if error.kind() == ErrorKind::WouldBlock)
    );
}

async fn answer_cross_team_original(server: &TcpListener, first: TcpStream, case: LateDenial) {
    reply_json(
        first,
        json!({"id":PRIVATE_POST,"channel_id":TARGET,"user_id":"user-a","message":"target","create_at":1}),
    )
    .await;

    // Let all three concurrent GETs arrive before any failing response can
    // cancel its siblings.
    let mut responses = Vec::new();
    for _ in 0..3 {
        responses.push(request(server, "fixture-a").await);
    }
    let mut failure = None;
    for (stream, path) in responses {
        if path == "/chat/api/v4/channels/target-room" {
            if matches!(
                case,
                LateDenial::MissingChannel | LateDenial::MismatchedChannel
            ) {
                assert!(failure.replace(stream).is_none());
            } else {
                reply_json(
                    stream,
                    json!({"id":TARGET,"team_id":"beta","name":"target","display_name":"Target","type":"P"}),
                )
                .await;
            }
        } else {
            assert!(path.starts_with("/chat/api/v4/channels/target-room/posts?"));
            if case == LateDenial::MissingHistory && failure.is_none() {
                failure = Some(stream);
            } else {
                reply_json(stream, json!({})).await;
            }
        }
    }
    match case {
        LateDenial::Rejoin => {
            let member = accept(server, MEMBER_A, "fixture-a").await;
            reply_not_found(member).await;
        }
        LateDenial::MismatchedChannel => {
            reply_json(
                failure.unwrap(),
                json!({"id":SOURCE,"team_id":"beta","name":"other","display_name":"Other","type":"P"}),
            )
            .await;
        }
        _ => reply_not_found(failure.unwrap()).await,
    }
}

async fn reply_not_found(mut stream: TcpStream) {
    stream
        .write_all(b"HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
        .await
        .unwrap();
}
