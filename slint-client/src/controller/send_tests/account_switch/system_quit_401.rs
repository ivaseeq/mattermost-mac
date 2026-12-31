use super::*;
use crate::{
    Postroom, UiState,
    controller::retained_drafts::{Action, Content, RestoreStatus},
    shutdown::{self, DrainError},
};
use slint::ComponentHandle;
use std::{cell::Cell, collections::HashMap, rc::Rc, sync::Mutex};

#[test]
fn system_quit_after_401_hands_off_the_last_edit_without_confirming_exit() {
    i_slint_backend_testing::init_no_event_loop();
    exercise(false);
}

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for the rendered quit dialog"]
fn dock_quit_waits_for_the_expired_frame_and_allows_keep_editing() {
    if crate::slint_event_loop_test::enter() {
        exercise(true);
    }
}

fn exercise(interactive: bool) {
    const LAST: &str = "The last edit in the expired editor";
    let ui = Postroom::new().unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (a, b) = runtime.block_on(async {
        (
            Server::start("system-quit-expiry-a").await,
            Server::start("system-quit-expiry-b").await,
        )
    });
    let (a1, a2, b1) = (
        session_handle(1, 1),
        session_handle(1, 2),
        session_handle(2, 1),
    );
    let profile = SharedProfile::new(vec![
        (a1.clone(), credentials(&a)),
        (b1.clone(), credentials(&b)),
    ]);
    profile.allow_manual_login(
        a2.clone(),
        SavedSession {
            login_session: true,
            ..credentials(&a)
        },
    );
    let pending_b = PendingSend {
        pending_id: "system-quit-existing-b".into(),
        channel_id: SAME_ROOM.into(),
        root_id: None,
        body: "Existing B outbox entry".into(),
        file_ids: Vec::new(),
    };
    let (dispatch, mut events, task, original, shown) = runtime.block_on(profile.scope(async {
        let mut disk_b = store(&b1, &b);
        disk_b.set_draft(SAME_ROOM, None, B_DRAFT).unwrap();
        disk_b.record_send(&pending_b).unwrap();
        let (dispatch, mut events, task) =
            account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                ForegroundPorts::default()
            });
        let (original, shown) = visit(&dispatch, &mut events, None, &a1, &a).await;
        (dispatch, events, task, original, shown)
    }));
    assert!(shown.draft.text.is_empty());
    let display = original.ports.draft_display.clone();
    assert!(display.render(&shown, &HashMap::new()));
    let state = Arc::new(Mutex::new(UiState {
        view: shown.clone(),
        draft_display: display,
        ..Default::default()
    }));
    let shutdown = shutdown::Shutdown::default();
    shutdown::wire_managed_exit(
        &shutdown,
        &ui,
        Some((&state, &original.activation, &original.ports)),
        &dispatch,
        runtime.handle(),
    );
    let finished = Rc::new(Cell::new(false));
    let finish = finished.clone();
    shutdown.install(move |_, _| {
        finish.set(true);
        Ok(())
    });

    runtime.block_on(async {
        timeout(WAIT, async {
            let mut expiry = a.hold_next_directory_401();
            assert!(dispatch.foreground(&original.activation, Command::Refresh(shown.epoch)));
            expiry.arrived().await;
            expiry.release();
            // Hold the vacancy away from the renderer, leaving A's last frame installed.
            loop {
                if matches!(event(&mut events).await, Event::Foreground(None)) {
                    break;
                }
            }
        })
        .await
        .expect("worker did not retire A after HTTP 401");
    });
    assert!(!dispatch.is_foreground(&original.activation));
    assert!(original.ports.slot.lock().unwrap().is_none());
    let last = edit(&shown, LAST);
    state.lock().unwrap().pending.insert(room(), last.clone());
    assert!(!dispatch.foreground(
        &original.activation,
        Command::Edit(shown.epoch, room(), last),
    ));

    if interactive {
        ui.show().unwrap();
        slint::select_bundled_translation("en").unwrap();
        ui.invoke_request_quit();
        assert!(!ui.get_checking_drafts());
        assert!(!ui.get_exit_warning_open());
        ui.invoke_abandon_unsaved_edits();
        crate::retire_workspace(&ui, &state, &original.ports);
        shutdown::wire_managed_exit(&shutdown, &ui, None, &dispatch, runtime.handle());
        assert!(
            ui.get_checking_drafts(),
            "Save did not resume after handoff"
        );
        keep_editing_after_retry(&ui, &runtime);
    } else {
        shutdown.finish_after_event_loop(&ui);
        assert!(matches!(shutdown.result(), Err(DrainError::Unconfirmed)));
    }
    assert!(!finished.get());
    assert!(!task.is_finished());
    // Drop the editor's copy. Restore must now obtain the text from the worker.
    state.lock().unwrap().pending.clear();

    runtime.block_on(profile.scope(async {
        timeout(WAIT * 4, async {
            let index = FakeCatalog.index().unwrap();
            assert!(index.active.is_none());
            assert_eq!(index.profiles, [b1.clone()]);
            let mut auth = ManualAuth::default();
            let (attempt, request) = auth.begin(
                None,
                a.origin.clone(),
                "fixture".into(),
                "synthetic-password".into(),
            );
            let mut intent = dispatch
                .begin_manual(attempt.clone(), None, None, index.active_revision)
                .unwrap();
            assert!(matches!(
                auth.complete(request.execute().await),
                Some((_, Outcome::Verified))
            ));
            let client = auth.take_verified(&attempt).unwrap();
            let result = dispatch
                .submit_manual(&mut intent, &attempt, client)
                .unwrap();
            let Some(ManualSignIn::Remembered(activation)) = result.await.unwrap().unwrap() else {
                panic!("expected an explicitly authenticated A");
            };
            let renewed = loop {
                if let Event::Foreground(Some(active)) = event(&mut events).await {
                    assert_eq!(active.activation, activation);
                    assert_eq!(active.handle, a2);
                    break active;
                }
            };
            let view = snapshot(&mut events, &renewed, |view| view.retained_drafts.channel).await;
            assert_eq!(view.server, a.origin);
            assert_eq!(view.selection.destination(false), Some(room()));
            assert!(view.draft.text.is_empty());
            assert!(
                store(&a2, &a)
                    .try_draft(SAME_ROOM, None)
                    .unwrap()
                    .is_empty()
            );
            assert!(dispatch.foreground(
                &activation,
                Command::RetainedDraft(view.epoch, view.intent, Action::Review(room())),
            ));
            let review = snapshot(&mut events, &renewed, |view| {
                view.retained_drafts
                    .review
                    .as_ref()
                    .is_some_and(|review| matches!(review.content, Content::Ready(_)))
            })
            .await;
            let (before_write, ready) = oneshot::channel();
            let (reply, restored) = oneshot::channel();
            assert!(dispatch.foreground(
                &activation,
                Command::RetainedDraft(
                    review.epoch,
                    review.intent,
                    Action::Restore {
                        review: review.retained_drafts.review.as_ref().unwrap().ticket,
                        editor_revision: review.draft.edit,
                        before_write,
                        reply,
                    },
                ),
            ));
            ready.await.unwrap().send(true).unwrap();
            assert_eq!(restored.await.unwrap(), RestoreStatus::Restored);
            snapshot(&mut events, &renewed, |view| {
                view.draft.text == LAST && !view.retained_drafts.channel
            })
            .await;
            assert!(dispatch.stop(ExitMode::Save).await);
            assert!(task.await.unwrap().is_none());
            let disk_a = store(&a2, &a);
            assert_eq!(disk_a.try_draft(SAME_ROOM, None).unwrap(), LAST);
            assert!(disk_a.pending_sends().unwrap().is_empty());
            let disk_b = store(&b1, &b);
            assert_eq!(disk_b.try_draft(SAME_ROOM, None).unwrap(), B_DRAFT);
            assert_eq!(disk_b.pending_sends().unwrap(), [pending_b]);
        })
        .await
        .expect("retained input did not complete Restore and Save");
    }));
    runtime.block_on(async {
        a.finish_and_assert_posts(&[]).await;
        b.finish_and_assert_posts(&[]).await;
    });
}

fn keep_editing_after_retry(ui: &Postroom, runtime: &tokio::runtime::Runtime) {
    use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};

    let completed = Rc::new(Cell::new(false));
    let result = completed.clone();
    let window = ui.clone_strong();
    let _entered = runtime.enter();
    slint::spawn_local(async move {
        let run = timeout(WAIT, async {
            for attempt in 0..2 {
                while !window.get_exit_warning_open() {
                    mock_elapsed_time(Duration::from_millis(32));
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                mock_elapsed_time(Duration::from_millis(32));
                assert!(!window.get_checking_drafts());
                assert!(window.window().is_visible());
                let label = if attempt == 0 {
                    "Try again"
                } else {
                    "Keep editing"
                };
                ElementHandle::find_by_accessible_label(&window, label)
                    .find(|element| {
                        element.accessible_role() == Some(AccessibleRole::Button)
                            && element.accessible_enabled() == Some(true)
                    })
                    .unwrap()
                    .invoke_accessible_default_action();
                if attempt == 0 {
                    assert!(window.get_checking_drafts());
                }
            }
            assert!(!window.get_exit_warning_open());
            assert!(!window.get_checking_drafts());
        })
        .await;
        result.set(run.is_ok());
        slint::quit_event_loop().unwrap();
    })
    .unwrap();
    slint::run_event_loop_until_quit().unwrap();
    assert!(completed.get(), "Quit did not offer Retry and Keep editing");
}
