use super::{
    Event, ExitMode, ForegroundPorts, SAME_ROOM, SAME_USER, Server, SharedProfile, WAIT,
    account_dispatch, credentials, session_handle, store, visit,
};
use crate::{
    Accounts, ComposerTools, ManagedAccounts, ManagedWorkspace, Postroom, apply_managed_event,
    composer::wire_return_test_store, shutdown, wire_managed_switch,
};
use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
use local_state::LocalState;
use slint::{
    ComponentHandle, Model, PhysicalSize,
    platform::{PointerEventButton, WindowEvent},
};
use std::{
    cell::RefCell,
    rc::Rc,
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};
use tokio::sync::oneshot;

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for the rendered Message editor"]
fn late_resumed_return_mode_cannot_send_from_the_switched_account() {
    // Keep A's blocking completion independent of B, and queue a fence behind A.
    let preference_runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(1)
        .build()
        .unwrap();
    let a_executor = preference_runtime.handle().clone();
    crate::run_add_ui_test(WAIT * 6, async move {
        let a = Server::start_named("return-mode-a", "alpha").await;
        let b = Server::start_named("return-mode-b", "beta").await;
        let (a_handle, b_handle) = (session_handle(1, 1), session_handle(2, 1));
        let profile = SharedProfile::new(vec![
            (a_handle.clone(), credentials(&a)),
            (b_handle.clone(), credentials(&b)),
        ]);
        let settings = tempfile::tempdir().unwrap();
        let path = settings.path().to_owned();
        for (server, enabled) in [(&a, true), (&b, false)] {
            LocalState::open_at(&path, &server.origin, SAME_USER)
                .unwrap()
                .set_send_on_return(enabled)
                .unwrap();
        }
        profile
            .scope(async {
                let runtime = tokio::runtime::Handle::current();
                let (dispatch, mut events, task) =
                    account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                        ForegroundPorts::default()
                    });
                let (a1, view) = visit(&dispatch, &mut events, None, &a_handle, &a).await;
                let ui = Postroom::new().unwrap();
                slint::select_bundled_translation("en").unwrap();
                ui.window().set_size(PhysicalSize::new(1180, 740));
                ui.show().unwrap();
                ui.window()
                    .dispatch_event(WindowEvent::WindowActiveChanged(true));
                let list = Rc::new(ManagedAccounts::default());
                let workspace = Rc::new(RefCell::new(None::<ManagedWorkspace>));
                let shutdown = shutdown::Shutdown::default();
                #[cfg(target_os = "macos")]
                let file_drop = crate::media::FileDrop::new(
                    &ui,
                    &crate::Ui::default(),
                    &tokio::sync::mpsc::unbounded_channel().0,
                    &a1.ports.navigation,
                );
                wire_managed_switch(&ui, dispatch.clone(), workspace.clone(), list.clone());
                let (started, loading_a) = oneshot::channel();
                let (release_a, held) = mpsc::channel();
                let gate = Arc::new(Mutex::new(Some((started, held))));
                let render = |event| {
                    let foreground = matches!(&event, Event::Foreground(Some(_)));
                    assert!(
                        !matches!(&event, Event::Failed(_)),
                        "account workflow failed"
                    );
                    apply_managed_event(
                        &ui,
                        &runtime,
                        &dispatch,
                        &mut workspace.borrow_mut(),
                        &shutdown,
                        &list,
                        event,
                        #[cfg(target_os = "macos")]
                        &file_drop,
                    );
                    if foreground {
                        let workspace = workspace.borrow();
                        let active = workspace.as_ref().unwrap();
                        let is_a = active.foreground.activation == a1.activation;
                        if !is_a {
                            assert_eq!(active.foreground.remembered.as_ref(), Some(&b_handle));
                        }
                        let path = path.clone();
                        let gate = gate.clone();
                        wire_return_test_store(
                            &ui,
                            if is_a {
                                a_executor.clone()
                            } else {
                                runtime.clone()
                            },
                            active.foreground.ports.slot.clone(),
                            active.state.clone(),
                            move |server, user| {
                                let store = LocalState::open_at(&path, server, user).unwrap();
                                if is_a {
                                    let (started, held) = gate.lock().unwrap().take().unwrap();
                                    assert!(store.send_on_return().unwrap());
                                    started.send(()).unwrap();
                                    held.recv_timeout(WAIT).unwrap();
                                }
                                Some(store)
                            },
                        );
                    }
                };
                render(Event::Foreground(Some(a1.clone())));
                render(Event::Snapshot(a1.activation.clone(), view));
                loading_a.await.unwrap();
                let tick = || mock_elapsed_time(Duration::from_millis(32));
                let mut pump = async |ready: &dyn Fn() -> bool| {
                    while !ready() {
                        while let Ok(event) = events.try_recv() {
                            render(event);
                        }
                        tick();
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                };
                let controls = ui.global::<Accounts>();
                let tools = ui.global::<ComposerTools>();
                pump(&|| !controls.get_busy() && controls.get_rows().row_count() == 2).await;
                assert!(
                    !tools.get_return_mode_ready(),
                    "A settings must still be held"
                );
                let row = controls
                    .get_rows()
                    .iter()
                    .find(|row| row.server.as_str() == b.origin)
                    .unwrap();
                assert!(!row.active && row.state == "online");
                controls.invoke_switch_account(row.key);
                pump(&|| {
                    ui.get_server_address().as_str() == b.origin
                        && ui.get_selected_room().as_str() == SAME_ROOM
                        && !ui.get_busy()
                        && tools.get_return_mode_ready()
                })
                .await;
                assert!(!dispatch.is_foreground(&a1.activation));
                assert!(!tools.get_send_on_return());
                assert!(!tools.get_return_mode_temporary());

                release_a.send(()).unwrap();
                a_executor.spawn_blocking(|| {}).await.unwrap();
                let (flushed, flush) = oneshot::channel();
                slint::invoke_from_event_loop(move || flushed.send(()).unwrap()).unwrap();
                flush.await.unwrap();
                assert!(tools.get_return_mode_ready());
                assert!(!tools.get_send_on_return());
                assert!(!tools.get_return_mode_temporary());
                let (b_visit, b_epoch, previous_edit) = {
                    let workspace = workspace.borrow();
                    let active = workspace.as_ref().unwrap();
                    assert_eq!(active.foreground.remembered.as_ref(), Some(&b_handle));
                    let view = &active.state.lock().unwrap().view;
                    assert!(view.draft.text.is_empty());
                    (
                        active.foreground.activation.clone(),
                        view.epoch,
                        view.draft.edit,
                    )
                };
                ElementHandle::find_by_accessible_label(&ui, "Message")
                    .find(|element| element.accessible_role() == Some(AccessibleRole::TextInput))
                    .unwrap()
                    .mock_single_click(PointerEventButton::Left);
                tick();
                for text in ["B draft", "\n"] {
                    ui.window()
                        .dispatch_event(WindowEvent::KeyPressed { text: text.into() });
                    ui.window()
                        .dispatch_event(WindowEvent::KeyReleased { text: text.into() });
                    tick();
                }
                assert_eq!(ui.get_draft().as_str(), "B draft\n");
                // The editor updates optimistically. Stop only after B's worker
                // has published the final edit from the managed command queue.
                pump(&|| {
                    let workspace = workspace.borrow();
                    let active = workspace.as_ref().unwrap();
                    assert_eq!(active.foreground.activation, b_visit);
                    assert!(dispatch.is_foreground(&b_visit));
                    let view = &active.state.lock().unwrap().view;
                    view.signed_in
                        && view.epoch == b_epoch
                        && view.selection.room.as_deref() == Some(SAME_ROOM)
                        && view.draft.edit > previous_edit
                        && view.draft.text == "B draft\n"
                })
                .await;
                assert!(dispatch.stop(ExitMode::Save).await);
                assert!(task.await.unwrap().is_none());
                assert!(
                    store(&a_handle, &a)
                        .try_draft(SAME_ROOM, None)
                        .unwrap()
                        .is_empty()
                );
                assert_eq!(
                    store(&b_handle, &b).try_draft(SAME_ROOM, None).unwrap(),
                    "B draft\n"
                );
                ui.hide().unwrap();
            })
            .await;
        a.finish_and_assert_posts(&[]).await;
        b.finish_and_assert_posts(&[]).await;
    });
}
