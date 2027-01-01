use super::super::{
    B_DRAFT, Event, FakeCatalog, ForegroundPorts, SAME_ROOM, Server, SharedProfile, WAIT,
    credentials, edit, room, session_handle, store, visit,
};
use crate::{
    Postroom, UiState,
    account_dispatch::{self, Selection},
    controller::{Command, session_binding::Catalog},
    draft_io::ExitMode,
    shutdown,
    workspace::Draft,
};
use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
use slint::{ComponentHandle, PhysicalSize, platform::WindowEvent};
use std::{
    cell::Cell,
    collections::HashMap,
    rc::Rc,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::oneshot, time::timeout};

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for the rendered quit dialog"]
fn keep_editing_after_partial_quit_reopens_stopped_and_retiring_accounts() {
    if !crate::slint_event_loop_test::enter() {
        return;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    let completed = Rc::new(Cell::new(false));
    let finished = completed.clone();
    slint::spawn_local(async move {
        finished.set(timeout(WAIT * 6, exercise()).await.is_ok());
        slint::quit_event_loop().unwrap();
    })
    .unwrap();
    slint::run_event_loop_until_quit().unwrap();
    assert!(
        completed.get(),
        "partial Quit and account recovery timed out"
    );
}

async fn exercise() {
    const C_DRAFT: &str = "Draft in C before partial Quit";
    const A_EDIT: &str = "A edit after choosing Keep editing";
    let a = Server::start("partial-quit-a-token").await;
    let b = Server::start("partial-quit-b-token").await;
    let c = Server::start("partial-quit-c-token").await;
    let (a_handle, b_handle, c_handle) = (
        session_handle(1, 1),
        session_handle(2, 1),
        session_handle(3, 1),
    );
    let profile = SharedProfile::new(vec![
        (a_handle.clone(), credentials(&a)),
        (b_handle.clone(), credentials(&b)),
        (c_handle.clone(), credentials(&c)),
    ]);

    profile
        .scope(async {
            let saved_a = store(&a_handle, &a);
            store(&b_handle, &b)
                .set_draft(SAME_ROOM, None, B_DRAFT)
                .unwrap();
            store(&c_handle, &c)
                .set_draft(SAME_ROOM, None, C_DRAFT)
                .unwrap();
            let (dispatch, mut events, task) =
                account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                    ForegroundPorts::default()
                });
            // Quit stops background workers in start order. C exits before B refuses Stop.
            let (c1, _) = visit(&dispatch, &mut events, None, &c_handle, &c).await;
            let (b1, _) = visit(&dispatch, &mut events, Some(&c1), &b_handle, &b).await;
            let (a1, view) = visit(&dispatch, &mut events, Some(&b1), &a_handle, &a).await;
            let (pause, paused) = oneshot::channel();
            assert!(
                b1.ports
                    .draft_check_pause
                    .lock()
                    .unwrap()
                    .replace(pause)
                    .is_none()
            );

            let ui = Postroom::new().unwrap();
            slint::select_bundled_translation("en").unwrap();
            ui.window().set_size(PhysicalSize::new(640, 500));
            ui.set_signed_in(true);
            ui.show().unwrap();
            ui.window()
                .dispatch_event(WindowEvent::WindowActiveChanged(true));
            let before = edit(&view, "A final draft at the first Quit");
            let after = Draft {
                edit: before.edit + 1,
                text: A_EDIT.into(),
            };
            ui.set_draft(before.text.as_str().into());
            let epoch = view.epoch;
            let display = a1.ports.draft_display.clone();
            assert!(display.render(&view, &HashMap::new()));
            let state = Arc::new(Mutex::new(UiState {
                view,
                pending: HashMap::from([(room(), before.clone())]),
                draft_display: display,
                ..Default::default()
            }));
            let shutdown = shutdown::Shutdown::default();
            shutdown::wire_managed_exit(
                &shutdown,
                &ui,
                Some((&state, &a1.activation, &a1.ports)),
                &dispatch,
                &tokio::runtime::Handle::current(),
            );
            ui.invoke_request_quit();
            assert!(ui.get_checking_drafts());
            let release_b = paused.await.unwrap();
            while ui.get_checking_drafts() {
                assert!(dispatch.is_foreground(&a1.activation));
                tokio::time::sleep(Duration::from_millis(10)).await;
                mock_elapsed_time(Duration::from_millis(32));
            }
            mock_elapsed_time(Duration::from_millis(32));
            assert!(ui.get_exit_warning_open());
            assert_eq!(ui.get_draft().as_str(), before.text);
            assert_eq!(saved_a.try_draft(SAME_ROOM, None).unwrap(), before.text);
            ElementHandle::find_by_accessible_label(&ui, "Keep editing")
                .find(|element| {
                    element.accessible_role() == Some(AccessibleRole::Button)
                        && element.accessible_enabled() == Some(true)
                })
                .expect("Quit refusal did not offer Keep editing")
                .invoke_accessible_default_action();
            assert!(!ui.get_exit_warning_open());
            assert!(!state.lock().unwrap().switching_account);
            assert!(dispatch.foreground(&a1.activation, Command::Edit(epoch, room(), after),));

            let (c2, view) = visit(&dispatch, &mut events, Some(&a1), &c_handle, &c).await;
            assert_ne!(c2.activation.worker_id(), c1.activation.worker_id());
            assert_eq!(view.draft.text, C_DRAFT);
            let index = FakeCatalog.index().unwrap();
            assert!(
                dispatch
                    .switch(Selection {
                        target: b_handle.clone(),
                        expected: index.active,
                        revision: index.active_revision,
                        foreground: Some(c2.activation.clone()),
                    })
                    .is_some()
            );
            // B still owns its writer. Switch must fail before detaching C or starting a replacement.
            loop {
                match events.recv().await.unwrap() {
                    Event::Failed(error) => {
                        assert_eq!(
                            error,
                            "The previous controller still owns this account’s drafts."
                        );
                        break;
                    }
                    Event::Foreground(_) | Event::SessionOnly(_) => {
                        panic!("Switch changed the foreground while B's writer was held");
                    }
                    _ => {}
                }
            }
            assert!(dispatch.is_foreground(&c2.activation));
            assert_eq!(
                FakeCatalog.index().unwrap().active.as_ref(),
                Some(&c_handle)
            );
            release_b.send(()).unwrap();
            let (b2, view) = visit(&dispatch, &mut events, Some(&c2), &b_handle, &b).await;
            assert_ne!(b2.activation.worker_id(), b1.activation.worker_id());
            assert_eq!(view.draft.text, B_DRAFT);
            let (c3, _) = visit(&dispatch, &mut events, Some(&b2), &c_handle, &c).await;
            assert_eq!(c3.activation.worker_id(), c2.activation.worker_id());
            let (a2, view) = visit(&dispatch, &mut events, Some(&c3), &a_handle, &a).await;
            assert_eq!(a2.activation.worker_id(), a1.activation.worker_id());
            assert_eq!(view.draft.text, A_EDIT);

            assert!(dispatch.stop(ExitMode::Save).await);
            assert!(task.await.unwrap().is_none());
            assert_eq!(saved_a.try_draft(SAME_ROOM, None).unwrap(), A_EDIT);
            assert_eq!(
                store(&b_handle, &b).try_draft(SAME_ROOM, None).unwrap(),
                B_DRAFT
            );
            assert_eq!(
                store(&c_handle, &c).try_draft(SAME_ROOM, None).unwrap(),
                C_DRAFT
            );
            ui.hide().unwrap();
        })
        .await;
    a.finish_and_assert_posts(&[]).await;
    b.finish_and_assert_posts(&[]).await;
    c.finish_and_assert_posts(&[]).await;
}
