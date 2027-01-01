#[path = "quit_retry/keep_editing.rs"]
mod keep_editing;

use super::{
    B_DRAFT, Event, FakeCatalog, ForegroundPorts, SAME_ROOM, Server, SharedProfile, WAIT,
    account_dispatch, credentials, edit, room, session_handle, store, visit,
};
use crate::{Postroom, UiState, controller::session_binding::Catalog, shutdown};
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
fn quit_retry_keeps_a_when_a_refuses_stop_after_checking_drafts() {
    exercise_quit_retry(false);
}

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for the rendered quit dialog"]
fn quit_retry_keeps_a_when_background_b_refuses_stop_after_checking_drafts() {
    exercise_quit_retry(true);
}

fn exercise_quit_retry(stall_background: bool) {
    if !crate::slint_event_loop_test::enter() {
        return;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    let (a_handle, b_handle) = (session_handle(1, 1), session_handle(2, 1));
    let (a, b) = runtime.block_on(async {
        (
            Server::start("quit-retry-a-token").await,
            Server::start("quit-retry-b-token").await,
        )
    });
    let profile = SharedProfile::new(vec![
        (a_handle.clone(), credentials(&a)),
        (b_handle.clone(), credentials(&b)),
    ]);
    let (dispatch, mut events, task, a1, view, paused, saved_a, saved_b) =
        runtime.block_on(profile.scope(async {
            let saved_a = store(&a_handle, &a);
            let mut saved_b = store(&b_handle, &b);
            saved_b.set_draft(SAME_ROOM, None, B_DRAFT).unwrap();
            let (dispatch, mut events, task) =
                account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                    ForegroundPorts::default()
                });
            let (b1, _) = visit(&dispatch, &mut events, None, &b_handle, &b).await;
            let (a1, view) = visit(&dispatch, &mut events, Some(&b1), &a_handle, &a).await;
            let ports = if stall_background {
                &b1.ports
            } else {
                &a1.ports
            };
            let (pause, paused) = oneshot::channel();
            assert!(
                ports
                    .draft_check_pause
                    .lock()
                    .unwrap()
                    .replace(pause)
                    .is_none()
            );
            (dispatch, events, task, a1, view, paused, saved_a, saved_b)
        }));

    let ui = Postroom::new().unwrap();
    slint::select_bundled_translation("en").unwrap();
    ui.window().set_size(PhysicalSize::new(640, 500));
    ui.set_signed_in(true);
    ui.show().unwrap();
    ui.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));

    let last = edit(&view, "Last A draft before Quit");
    ui.set_draft(last.text.as_str().into());
    let display = a1.ports.draft_display.clone();
    assert!(display.render(&view, &HashMap::new()));
    let state = Arc::new(Mutex::new(UiState {
        view,
        pending: HashMap::from([(room(), last.clone())]),
        draft_display: display,
        ..Default::default()
    }));
    let shutdown = shutdown::Shutdown::default();
    shutdown::wire_managed_exit(
        &shutdown,
        &ui,
        Some((&state, &a1.activation, &a1.ports)),
        &dispatch,
        runtime.handle(),
    );
    let scope = dispatch.exit_scope(Some(&a1.activation)).unwrap();
    let retry_clicked = Rc::new(Cell::new(false));
    let clicked = retry_clicked.clone();
    let window = ui.clone_strong();
    let check_dispatch = dispatch.clone();
    let visit = a1.activation.clone();
    let expected = last.text.clone();
    slint::spawn_local(async move {
        if timeout(WAIT * 4, async {
            window.invoke_request_quit();
            assert!(window.get_checking_drafts());
            let release = paused.await.unwrap();
            while window.get_checking_drafts() {
                assert!(
                    check_dispatch.is_foreground(&visit),
                    "Quit dropped A's live editor"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
                mock_elapsed_time(Duration::from_millis(32));
            }
            mock_elapsed_time(Duration::from_millis(32));
            assert!(window.get_exit_warning_open());
            assert!(window.get_signed_in());
            assert_eq!(window.get_draft().as_str(), expected);
            assert!(check_dispatch.exit_scope(Some(&visit)) == Some(scope));
            assert!(!state.lock().unwrap().switching_account);
            while let Ok(event) = events.try_recv() {
                assert!(!matches!(
                    event,
                    Event::Foreground(_) | Event::SessionOnly(_)
                ));
            }
            assert_eq!(saved_a.try_draft(SAME_ROOM, None).unwrap(), expected);
            let retry = ElementHandle::find_by_accessible_label(&window, "Try again")
                .find(|element| {
                    element.accessible_role() == Some(AccessibleRole::Button)
                        && element.accessible_enabled() == Some(true)
                })
                .expect("Quit refusal did not offer Try again");
            release.send(()).unwrap();
            retry.invoke_accessible_default_action();
            assert!(window.get_checking_drafts());
            clicked.set(true);
            // Successful Quit ends the event loop. Fail boundedly if Retry stalls.
            std::future::pending::<()>().await;
        })
        .await
        .is_err()
        {
            slint::quit_event_loop().unwrap();
        }
    })
    .unwrap();
    slint::run_event_loop_until_quit().unwrap();
    assert!(retry_clicked.get(), "Quit did not offer a usable Retry");

    runtime.block_on(async {
        assert!(timeout(WAIT, task).await.unwrap().unwrap().is_none());
        profile
            .scope(async {
                assert_eq!(
                    store(&a_handle, &a).try_draft(SAME_ROOM, None).unwrap(),
                    last.text
                );
                assert_eq!(saved_b.try_draft(SAME_ROOM, None).unwrap(), B_DRAFT);
                assert_eq!(
                    FakeCatalog.index().unwrap().active.as_ref(),
                    Some(&a_handle)
                );
            })
            .await;
        a.finish_and_assert_posts(&[]).await;
        b.finish_and_assert_posts(&[]).await;
    });
}
