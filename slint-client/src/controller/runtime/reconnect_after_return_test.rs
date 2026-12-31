use super::*;
use crate::controller::{
    Error, Job, LiveEvent,
    send_tests::{ROOM, USER, WAIT, json_reply, request, sending_controller},
    tests::history_post,
};
use std::collections::HashMap;
use tokio::{net::TcpListener, time::timeout};

async fn account(profile: &std::path::Path, draft: &str) -> Controller {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}/", server.local_addr().unwrap());
    let open = || local_state::LocalState::open_at(profile, &address, USER).unwrap();
    open().set_draft(ROOM, None, draft).unwrap();
    let (mut controller, ()) = timeout(WAIT, async {
        tokio::join!(sending_controller(&address, open), async {
            let (mut stream, _) = server.accept().await.unwrap();
            assert_eq!(
                request(&mut stream).await.0,
                "GET /api/v4/users/me HTTP/1.1"
            );
            json_reply(
                stream,
                serde_json::json!({"id": USER, "username": "fixture"}),
            )
            .await;
        })
    })
    .await
    .unwrap();
    controller.managed_runtime = true;
    controller.live_online = true;
    controller.connected = true;
    controller.status = "Connected".into();
    controller
}

fn attach(controller: &mut Controller) {
    // Supply directory and history completions explicitly so their ordering
    // relative to the disconnect is independent of the executor.
    let client = controller.client.take();
    controller.attach_foreground(ForegroundPorts::default());
    controller.client = client;
}

fn history(controller: &mut Controller, posts: mm_client::Result<(Vec<mm_client::Post>, bool)>) {
    controller.complete(Job::View {
        epoch: controller.epoch,
        intent: controller.intent,
        generation: controller.view_generation.load(Ordering::Acquire),
        revision: controller.view_revision,
        selection: controller.workspace.selection.clone(),
        posts,
        replies: None,
    });
}

fn confirm_and_display(controller: &mut Controller, expected: &str) {
    controller.awaiting_foreground_directory = false;
    controller.ensure_editors();
    controller.view_membership = controller.membership_revision;
    history(
        controller,
        Ok((vec![history_post("confirmed", 1, ROOM)], false)),
    );
    assert!(controller.foreground_ready());
    let view = controller.foreground_snapshot();
    assert_eq!(view.draft.text, expected);
    assert!(controller.draft_display.render(&view, &HashMap::new()));
}

#[tokio::test]
async fn returned_account_keeps_confirmed_editor_in_both_transport_failure_orders() {
    for history_first in [true, false] {
        let profile = tempfile::tempdir().unwrap();
        let mut a = account(profile.path(), "A's saved draft").await;
        let mut b = account(profile.path(), "B's independent draft").await;
        attach(&mut a);
        confirm_and_display(&mut a, "A's saved draft");
        let first_intent = a.intent;
        a.detach_foreground().await;
        attach(&mut b);
        confirm_and_display(&mut b, "B's independent draft");
        b.detach_foreground().await;
        attach(&mut a);
        assert!(a.intent > first_intent);
        confirm_and_display(&mut a, "A's saved draft");

        if history_first {
            history(&mut a, Err(Error::Transport));
            assert!(
                a.foreground_ready(),
                "a transport error alone retired the confirmed view"
            );
            assert_eq!(a.foreground_snapshot().status, "Reconnecting…");
        }
        assert!(a.live_event(Some(LiveEvent::Disconnected)));
        if !history_first {
            history(&mut a, Err(Error::Transport));
        }

        let offline = a.foreground_snapshot();
        let (key, draft) = offline.local_editor.expect("A's confirmed editor was lost");
        assert_eq!(key.room, ROOM);
        assert_eq!(draft.text, "A's saved draft");
        assert!(offline.workspace_withheld);
        assert!(offline.posts.is_empty());
        assert!(!a.foreground_ready());
        assert!(a.slot.lock().unwrap().is_none());
        assert!(a.visibility.lock().unwrap().is_none());
        a.foreground_command(Command::Send(offline.epoch, key, draft, vec![]))
            .await;
        assert!(
            a.store
                .as_ref()
                .unwrap()
                .pending_sends()
                .unwrap()
                .is_empty()
        );
    }
}

#[tokio::test]
async fn returned_account_cannot_use_the_previous_visits_editor_before_confirmation() {
    let profile = tempfile::tempdir().unwrap();
    let mut a = account(profile.path(), "A's saved draft").await;
    attach(&mut a);
    confirm_and_display(&mut a, "A's saved draft");
    a.detach_foreground().await;
    attach(&mut a);
    assert!(!a.foreground_ready());
    history(&mut a, Err(Error::Transport));
    assert!(a.live_event(Some(LiveEvent::Disconnected)));
    let offline = a.foreground_snapshot();
    assert!(offline.workspace_withheld);
    assert!(offline.local_editor.is_none());
    assert_eq!(
        a.store.as_ref().unwrap().try_draft(ROOM, None).unwrap(),
        "A's saved draft"
    );
}
