use super::{Action, RetainedDeliveryFixture};
use crate::{
    Command, Navigation, Postroom, RetainedDrafts, Ui, Visibility,
    controller::{
        runtime::fixture_remembered_binding,
        send_tests::{credentials::FakeCatalog, finish, request_with_headers},
        session_binding::Catalog,
    },
    workspace::Destination,
};
use i_slint_backend_testing::{init_integration_test_with_mock_time, mock_elapsed_time};
use slint::ComponentHandle;
use std::{cell::RefCell, io::ErrorKind, rc::Rc, sync::Arc, time::Duration};
use tokio::{io::AsyncWriteExt, net::TcpStream, time::timeout};

#[test]
#[ignore = "requires the production Restore callback"]
fn restore_callback_saves_the_empty_editor_without_posting() {
    run(false);
}

#[test]
#[ignore = "requires the production Restore callback"]
fn restore_callback_preserves_an_edit_accepted_during_access_check() {
    run(true);
}

fn run(concurrent_edit: bool) {
    init_integration_test_with_mock_time();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    let result = Rc::new(RefCell::new(None));
    let completed = result.clone();
    slint::spawn_local(async move {
        let outcome = timeout(Duration::from_secs(8), exercise(concurrent_edit)).await;
        *completed.borrow_mut() = Some(outcome);
        slint::quit_event_loop().unwrap();
    })
    .unwrap();
    slint::run_event_loop_until_quit().unwrap();
    result
        .borrow_mut()
        .take()
        .expect("Restore test did not finish")
        .expect("Restore callback timed out");
}

async fn ok(stream: &mut TcpStream, body: &str) {
    stream.write_all(format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len(),
    ).as_bytes()).await.unwrap();
}

async fn exercise(concurrent_edit: bool) {
    let (listener, mut fixture) = RetainedDeliveryFixture::with_server().await;
    fixture.profile.scope(async {
        let controller = &mut fixture.controller;
        let key = Destination { room: "room".into(), root: None };
        let client = controller.client.clone().unwrap();
        assert!(FakeCatalog.set_active(&fixture.original).unwrap());
        let binding = fixture_remembered_binding(&client, &fixture.original);
        controller.managed_runtime = true;
        controller.install_authenticated(&super::super::super::open_sessions().unwrap(), client.clone(), binding, true);
        controller.workspace.selection.team = "team".into();
        controller.workspace.known_rooms.insert(key.room.clone());
        controller.view_ready = Some(controller.workspace.selection.clone());
        controller.retained_review.active.as_mut().unwrap().selection = controller.workspace.selection.clone();
        controller.ensure_draft(&key);

        let ui = Postroom::new().unwrap();
        let state = Ui::default();
        let navigation = Navigation::default();
        let visibility = Visibility::default();
        let (commands, mut queue) = tokio::sync::mpsc::unbounded_channel();
        crate::retained_drafts::wire(&ui, &state, &commands, &navigation);
        ui.show().unwrap();
        let panel = ui.global::<RetainedDrafts>();
        panel.set_restore_mode(true);

        // Start from the regular form. Publish the fixture's already-authorized
        // review after observing that the shell requested the exact destination.
        let mut initial = controller.snapshot();
        initial.retained_drafts.review = None;
        initial.retained_drafts.channel = true;
        crate::render(&ui, &state, &navigation, &visibility, Arc::new(initial));
        ui.invoke_review_retained_draft(false);
        assert!(matches!(queue.try_recv(), Ok(Command::RetainedDraft(_, _, Action::Review(destination))) if destination == key));
        crate::render(&ui, &state, &navigation, &visibility, Arc::new(controller.snapshot()));
        assert!(ui.get_retained_draft_open());
        assert!(ui.get_draft().is_empty());
        assert!(panel.get_body().is_empty());
        assert!(panel.invoke_restore(), "Restore must be wired by the production form");
        let command = queue.recv().await.expect("Restore callback must enqueue a command");
        assert!(matches!(&command, Command::RetainedDraft(_, _, Action::Restore { .. })));
        // Route the whole command, including the production write-permission
        // handshake once available. The test never grants permission itself.
        controller.command(command);

        let (mut channel, _) = listener.accept().await.unwrap();
        let (request, _) = request_with_headers(&mut channel).await;
        assert!(request.starts_with("GET /chat/api/v4/channels/room "));
        ok(&mut channel, r#"{"id":"room","team_id":"team","type":"P","name":"private","display_name":"Private"}"#).await;
        drop(channel);
        let (mut member, _) = listener.accept().await.unwrap();
        let (request, _) = request_with_headers(&mut member).await;
        assert!(request.starts_with(&format!("GET /chat/api/v4/channels/room/members/{} ", client.me().id)));
        assert!(!panel.get_restore_writing(), "the editor must stay writable while access is pending");
        let pending = concurrent_edit.then(|| {
            // Hold the normal edit delivery at the UI boundary. Only the UI
            // knows about this newer revision when write permission is requested.
            let (epoch, destination, draft) = state.lock().unwrap()
                .edit("new editor text".into(), false).expect("editor must accept the edit");
            assert_eq!(destination, key);
            ui.set_draft(draft.text.clone().into());
            (epoch, destination, draft)
        });
        let membership = serde_json::json!({"channel_id": "room", "user_id": client.me().id});
        ok(&mut member, &membership.to_string()).await;
        drop(member);
        while !controller.jobs.is_empty() || panel.get_restore_pending() || panel.get_restore_writing() {
            if !controller.jobs.is_empty() {
                finish(controller).await;
                crate::render(&ui, &state, &navigation, &visibility, Arc::new(controller.snapshot()));
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let disk = FakeCatalog.open_local_state(&fixture.original, client.server(), &client.me().id)
            .unwrap().unwrap();
        let text = if let Some((epoch, destination, draft)) = pending {
            assert_eq!(ui.get_draft().as_str(), "new editor text");
            assert!(disk.try_draft(&key.room, None).unwrap().is_empty(), "Restore wrote despite the newer UI revision");
            controller.command(Command::Edit(epoch, destination, draft));
            "new editor text"
        } else {
            "held input"
        };
        assert_eq!(ui.get_draft().as_str(), text);
        assert!(controller.writer.as_ref().unwrap().fence());
        assert_eq!(disk.try_draft(&key.room, None).unwrap(), text);
        assert!(disk.pending_sends().unwrap().is_empty());
        if concurrent_edit {
            assert_eq!(controller.retained_draft_inputs[0].edits[&key].text, "held input");
        } else {
            assert!(controller.retained_draft_inputs.is_empty());
        }
        controller.stop_jobs_for_exit().await;
        assert!(queue.try_recv().is_err(), "Restore queued an unexpected action");
        // Both handled requests were GET. After controller quiescence reject
        // any additional connection, including an unexpected message POST.
        assert!(matches!(listener.into_std().unwrap().accept(), Err(error) if error.kind() == ErrorKind::WouldBlock));
        ui.hide().unwrap();
    }).await;
}

#[path = "restore_thread_test.rs"]
mod restore_thread;
