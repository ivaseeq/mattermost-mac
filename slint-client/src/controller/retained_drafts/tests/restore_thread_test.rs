use super::{
    Action, Command, ComponentHandle, Destination, FakeCatalog, Navigation, Postroom,
    RetainedDeliveryFixture, RetainedDrafts, Ui, Visibility, finish, fixture_remembered_binding,
    ok, request_with_headers,
};
use crate::{
    controller::{
        retained_drafts::{RetainedAddress, ReviewTarget},
        session_binding::Catalog,
    },
    draft_io::ExitMode,
    shutdown::{ExitCheck, Shutdown},
};
use i_slint_backend_testing::{init_integration_test_with_mock_time, mock_elapsed_time};
use slint::PhysicalSize;
use std::{
    cell::{Cell, RefCell},
    io::ErrorKind,
    rc::Rc,
    sync::Arc,
    time::Duration,
};
use tokio::{net::TcpListener, time::timeout};

const ROOM: &str = "room";
const ROOT: &str = "root";
const CHANNEL_TEXT: &str = "Existing channel draft";
const LAST_REPLY: &str = "Last accepted reply edit";

#[test]
fn restore_thread_conflict_keeps_latest_reply_through_quit_and_reopen() {
    init_integration_test_with_mock_time();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    let completed = Rc::new(RefCell::new(None));
    let finished = completed.clone();
    slint::spawn_local(async move {
        *finished.borrow_mut() = Some(exercise().await);
    })
    .unwrap();
    let timed_out = Rc::new(Cell::new(false));
    let watchdog = timed_out.clone();
    slint::spawn_local(async move {
        tokio::time::sleep(Duration::from_secs(8)).await;
        watchdog.set(true);
        slint::quit_event_loop().unwrap();
    })
    .unwrap();

    slint::run_event_loop_until_quit().unwrap();
    assert!(!timed_out.get(), "ordinary Quit must end the event loop");
    let (ui, listener, mut fixture) = completed.borrow_mut().take().expect("Quit timed out");
    assert!(
        !ui.get_checking_drafts(),
        "Quit must acknowledge the draft check"
    );
    assert!(!ui.get_exit_warning_open());
    runtime.block_on(fixture.profile.scope(async {
        let controller = &mut fixture.controller;
        let client = controller.client.clone().unwrap();
        assert!(controller.jobs.is_empty());
        controller.stop_jobs_for_exit().await;
        assert!(controller.writer.take().unwrap().finish(ExitMode::Save));
        drop(controller.store.take());

        let reopened = FakeCatalog
            .open_local_state(&fixture.original, client.server(), &client.me().id)
            .unwrap()
            .unwrap();
        assert_eq!(reopened.try_draft(ROOM, Some(ROOT)).unwrap(), LAST_REPLY);
        assert_eq!(reopened.try_draft(ROOM, None).unwrap(), CHANNEL_TEXT);
        assert!(reopened.pending_sends().unwrap().is_empty());
    }));
    assert!(
        matches!(
            listener.into_std().unwrap().accept(),
            Err(error) if error.kind() == ErrorKind::WouldBlock
        ),
        "only the three access GETs may reach the fixture"
    );
    ui.hide().unwrap();
}

async fn exercise() -> (Postroom, TcpListener, RetainedDeliveryFixture) {
    let (listener, mut fixture) = RetainedDeliveryFixture::with_server().await;
    let ui = Postroom::new().unwrap();
    let shutdown = Shutdown::default();
    fixture.profile.scope(async {
        let controller = &mut fixture.controller;
        let channel = Destination { room: ROOM.into(), root: None };
        let reply = Destination { room: ROOM.into(), root: Some(ROOT.into()) };
        let client = controller.client.clone().unwrap();
        assert!(FakeCatalog.set_active(&fixture.original).unwrap());
        FakeCatalog.open_local_state(&fixture.original, client.server(), &client.me().id)
            .unwrap().unwrap().set_draft(ROOM, None, CHANNEL_TEXT).unwrap();
        let binding = fixture_remembered_binding(&client, &fixture.original);
        controller.managed_runtime = true;
        controller.install_authenticated(&crate::controller::open_sessions().unwrap(), client.clone(), binding, true);
        controller.workspace.selection.team = "team".into();
        controller.workspace.selection.thread(Some(ROOT.into()));
        controller.workspace.known_rooms.insert(ROOM.into());
        controller.root_post = Some(crate::controller::tests::history_post(ROOT, 1, ROOM));
        controller.view_ready = Some(controller.workspace.selection.clone());
        let edits = &mut controller.retained_draft_inputs[0].edits;
        let held = edits.remove(&channel).unwrap();
        edits.insert(reply.clone(), held);
        let review = controller.retained_review.active.as_mut().unwrap();
        review.selection = controller.workspace.selection.clone();
        review.thread_posts = Some(controller.visible_post_revision);
        review.target = ReviewTarget::Editor(RetainedAddress { origin: 1, destination: reply.clone() });
        controller.ensure_draft(&channel);
        controller.ensure_draft(&reply);

        let state = Ui::default();
        let navigation = Navigation::default();
        let visibility = Visibility::default();
        let (commands, mut queue) = tokio::sync::mpsc::unbounded_channel();
        crate::wire_callbacks(&ui, &state, &commands, &navigation, &visibility);
        crate::retained_drafts::wire(&ui, &state, &commands, &navigation);
        let _exit = ExitCheck::wire(&shutdown, &ui, state.clone(), commands, tokio::runtime::Handle::current());
        ui.window().set_size(PhysicalSize::new(1180, 790));
        ui.show().unwrap();
        let panel = ui.global::<RetainedDrafts>();
        panel.set_restore_mode(true);
        let render = |view| {
            crate::render(&ui, &state, &navigation, &visibility, Arc::new(view));
            mock_elapsed_time(Duration::from_millis(32));
        };
        let mut initial = controller.snapshot();
        initial.retained_drafts.review = None;
        render(initial);
        ui.invoke_review_retained_draft(true);
        assert!(matches!(queue.try_recv(), Ok(Command::RetainedDraft(_, _, Action::Review(key))) if key == reply));
        render(controller.snapshot());
        assert_eq!(ui.get_thread_root().as_str(), ROOT);
        assert_eq!(ui.get_draft().as_str(), CHANNEL_TEXT);
        assert!(ui.get_reply_draft().is_empty());
        assert!(panel.invoke_restore());
        let restore = queue.recv().await.unwrap();
        assert!(matches!(&restore, Command::RetainedDraft(_, _, Action::Restore { .. })));
        controller.command(restore);

        let (mut room, _) = listener.accept().await.unwrap();
        assert!(request_with_headers(&mut room).await.0.starts_with("GET /chat/api/v4/channels/room "));
        ok(&mut room, r#"{"id":"room","team_id":"team","type":"P","name":"private","display_name":"Private"}"#).await;
        drop(room);
        let (mut root, _) = listener.accept().await.unwrap();
        assert!(request_with_headers(&mut root).await.0.starts_with("GET /chat/api/v4/posts/root "));
        ok(&mut root, r#"{"id":"root","channel_id":"room","user_id":"isolated-user","message":"fixture","create_at":1}"#).await;
        drop(root);
        let (mut member, _) = listener.accept().await.unwrap();
        assert!(request_with_headers(&mut member).await.0.starts_with(&format!(
            "GET /chat/api/v4/channels/room/members/{} ", client.me().id
        )));
        assert!(panel.get_restore_pending());
        assert!(!panel.get_restore_writing());
        // Match the Slint editor's normal ordering: its bound text changes,
        // then the callback queues the revision. Hold delivery to the worker.
        ui.set_reply_draft(LAST_REPLY.into());
        ui.invoke_change_draft(LAST_REPLY.into(), true);
        let edit = queue.try_recv().expect("the reply editor must queue its edit");
        assert!(matches!(&edit, Command::Edit(_, key, draft) if key == &reply && draft.text == LAST_REPLY));
        let membership = serde_json::json!({"channel_id": ROOM, "user_id": client.me().id});
        ok(&mut member, &membership.to_string()).await;
        drop(member);

        finish(controller).await;
        finish(controller).await;
        timeout(Duration::from_secs(2), async {
            while panel.get_restore_pending() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }).await.unwrap();
        assert_eq!(panel.get_restore_status(), 1, "Restore must report an editor conflict");
        assert_eq!(controller.retained_draft_inputs[0].edits[&reply].text, "held input");
        render(controller.snapshot());
        assert_eq!(ui.get_reply_draft().as_str(), LAST_REPLY);
        assert_eq!(ui.get_draft().as_str(), CHANNEL_TEXT);
        assert!(controller.store.as_ref().unwrap().try_draft(ROOM, Some(ROOT)).unwrap().is_empty());

        controller.command(edit);
        // A conflict preserves the held text, so ordinary Quit must refuse
        // until the user resolves it. Discard only the reviewed held draft.
        assert!(!controller.drafts_ready_for_exit());
        let ticket = controller.retained_review.active.as_ref().unwrap().ticket;
        panel.invoke_finish(true);
        ui.invoke_close_retained_draft();
        let discard = queue.try_recv().expect("confirming discard must queue the reviewed draft");
        assert!(matches!(&discard, Command::RetainedDraft(_, _, Action::Discard(id)) if *id == ticket));
        controller.command(discard);
        assert!(controller.retained_draft_inputs.is_empty());
        render(controller.snapshot());
        assert_eq!(ui.get_reply_draft().as_str(), LAST_REPLY);
        assert_eq!(ui.get_draft().as_str(), CHANNEL_TEXT);

        ui.invoke_request_quit();
        let check = queue.try_recv().expect("ordinary Quit must ask the controller to save");
        assert!(matches!(&check, Command::CheckDrafts(_)));
        controller.command(check);
        assert!(queue.try_recv().is_err());
    }).await;
    (ui, listener, fixture)
}
