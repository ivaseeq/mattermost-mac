use super::{Command, Controller, oneshot};
use crate::{
    controller::{
        Job,
        cancel_navigation_test::accept_original,
        send_tests::{logout_fixture, request_with_headers},
    },
    next_navigation,
};
use mm_client::LiveEvent;
use std::time::Duration;
use tokio::{io::AsyncWriteExt, net::TcpListener, time::timeout};

const SOURCE: &str = "source-room";
const ORIGINAL: &str = "target-post";

async fn reconnecting_source() -> (TcpListener, Controller) {
    let (server, client) = timeout(Duration::from_secs(5), logout_fixture(false))
        .await
        .unwrap();
    let mut controller = Controller {
        client: Some(client),
        managed_runtime: true,
        epoch: 5,
        ..Controller::default()
    };
    controller.workspace.select_room(Some(SOURCE.into()));
    controller.view_ready = Some(controller.workspace.selection.clone());
    assert!(controller.foreground_ready());
    controller.live_event(Some(LiveEvent::Connected));
    (server, controller)
}

async fn open_original(controller: &mut Controller, intent: u64) {
    controller
        .foreground_command(Command::OpenOriginal(
            controller.epoch,
            intent,
            ORIGINAL.into(),
            false,
        ))
        .await;
}

async fn pending_original() -> (TcpListener, Controller) {
    let (server, mut controller) = reconnecting_source().await;
    let intent = next_navigation(&controller.navigation);
    open_original(&mut controller, intent).await;
    assert!(!controller.foreground_ready());
    assert_eq!(
        controller.foreground_navigation.as_ref().unwrap().intent,
        intent
    );
    assert!(controller.open_job.is_none());
    (server, controller)
}

#[tokio::test]
async fn source_revocation_retires_deferred_original_before_recovery() {
    let (server, mut controller) = pending_original().await;

    controller.live_event(Some(LiveEvent::MembershipChanged(Some(SOURCE.into()))));
    assert!(controller.denied.contains_key(SOURCE));
    assert!(controller.foreground_ready());
    assert!(controller.workspace.selection.room.is_none());

    controller.resume_foreground_navigation();
    assert!(
        controller.open_job.is_none(),
        "a request from the revoked channel must not start after recovery"
    );
    assert!(controller.foreground_navigation.is_none());

    // A fresh user request is independent of the discarded request's source.
    let intent = next_navigation(&controller.navigation);
    open_original(&mut controller, intent).await;
    timeout(Duration::from_secs(5), accept_original(&server))
        .await
        .expect("a fresh click must start its own lookup");
}

#[tokio::test]
async fn source_denial_in_held_backfill_retires_deferred_original() {
    timeout(Duration::from_secs(5), async {
        let (server, mut controller) = reconnecting_source().await;
        controller.refresh_view();
        let (mut stream, _) = server.accept().await.unwrap();
        let (head, _) = request_with_headers(&mut stream).await;
        assert!(head.starts_with("GET /chat/api/v4/channels/source-room/posts?"));

        // The UI's new intent is visible before the worker handles its command.
        let intent = next_navigation(&controller.navigation);
        stream
            .write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
        let result = controller.jobs.join_next().await.unwrap().unwrap();
        assert!(matches!(&result, Job::View { posts: Err(_), .. }));
        controller.complete(result);
        assert!(controller.deferred_view.is_some());

        // Staging the new action consumes the held backfill and applies the
        // source denial before the action can be replayed.
        open_original(&mut controller, intent).await;
        assert!(controller.denied.contains_key(SOURCE));
        assert!(controller.foreground_ready());
        assert_eq!(controller.foreground_snapshot().intent, intent);
        assert!(controller.foreground_navigation.is_none());
        assert!(controller.open_job.is_none());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn neighboring_revocation_keeps_deferred_original_for_the_current_source() {
    const NEIGHBOR: &str = "neighbor-room";
    let (server, mut controller) = pending_original().await;
    controller.workspace.known_rooms.insert(NEIGHBOR.into());

    controller.live_event(Some(LiveEvent::MembershipChanged(Some(NEIGHBOR.into()))));
    assert!(controller.denied.contains_key(NEIGHBOR));
    assert!(controller.foreground_navigation.is_some());
    assert!(controller.open_job.is_none());

    controller.view_ready = Some(controller.workspace.selection.clone());
    controller.resume_foreground_navigation();
    timeout(Duration::from_secs(5), accept_original(&server))
        .await
        .expect("a request from the current channel must survive neighboring revocation");
}

#[tokio::test]
async fn detaching_the_account_discards_its_deferred_navigation() {
    let (_server, mut controller) = pending_original().await;

    // The old worker can keep its session and reconnect later. Its request
    // must be gone when the visit ends, before any new intent is assigned.
    let epoch = controller.epoch;
    controller.detach_foreground().await;
    assert!(controller.foreground_navigation.is_none());
    assert_eq!(controller.epoch, epoch);
}

#[tokio::test]
async fn a_new_add_intent_discards_deferred_navigation_before_recovery() {
    let (_server, mut controller) = pending_original().await;
    let intent = next_navigation(&controller.navigation);
    let (reply, result) = oneshot::channel();

    controller
        .foreground_command(Command::CancelPendingNavigation {
            epoch: controller.epoch,
            intent,
            reply,
        })
        .await;
    assert!(result.await.unwrap().is_none());
    assert_eq!(controller.foreground_snapshot().intent, intent);
    assert!(!controller.foreground_ready());
    controller.resume_foreground_navigation();
    assert!(controller.foreground_navigation.is_none());

    controller.view_ready = Some(controller.workspace.selection.clone());
    assert!(controller.foreground_ready());
    controller.resume_foreground_navigation();
    assert!(controller.open_job.is_none());
    assert!(controller.foreground_navigation.is_none());
    assert_eq!(
        controller.foreground_snapshot().selection.room.as_deref(),
        Some(SOURCE)
    );
}
