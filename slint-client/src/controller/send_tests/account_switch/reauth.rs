use super::{
    B_DRAFT, Catalog, Event, ExitMode, FakeCatalog, ForegroundPorts, SAME_ROOM, Server,
    SharedProfile, WAIT, account_dispatch, credentials, session_handle, store, visit,
};
use crate::{
    Accounts, Command, ManagedAccounts, ManagedWorkspace, Postroom, RetainedDrafts,
    apply_managed_event, login_form, shutdown,
};
use i_slint_backend_testing::mock_elapsed_time;
use local_state::{PendingSend, SavedSession, SessionRemoval};
use slint::{ComponentHandle, Model, PhysicalSize, platform::WindowEvent};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};
use tokio::time::timeout;

#[test]
fn reauth_after_catalog_outage_can_send_once_and_preserve_the_next_edit() {
    run_workflow(ExpiryCleanup::FixtureRetry);
}

#[test]
fn reauth_retries_expired_handle_removal_after_catalog_recovers() {
    run_workflow(ExpiryCleanup::ApplicationRetry);
}

#[test]
fn deferred_expiry_login_preserves_a_concurrent_selection() {
    run_workflow(ExpiryCleanup::SelectOtherAccount);
}

#[test]
fn deferred_expiry_login_preserves_a_concurrent_reselection_of_the_old_handle() {
    run_workflow(ExpiryCleanup::ReselectExpiredHandle);
}

#[test]
fn deferred_reauth_after_publish_read_failure_reuses_a2() {
    run_workflow(ExpiryCleanup::RetryPublished);
}

#[test]
fn deferred_reauth_after_publish_read_failure_preserves_a_new_selection() {
    run_workflow(ExpiryCleanup::RetryPublishedAfterSwitch);
}

#[test]
fn reauth_after_directory_401_restores_the_final_editor_input() {
    run_workflow(ExpiryCleanup::RestoreFinalInput);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExpiryCleanup {
    FixtureRetry,
    ApplicationRetry,
    SelectOtherAccount,
    ReselectExpiredHandle,
    RetryPublished,
    RetryPublishedAfterSwitch,
    RestoreFinalInput,
}

impl ExpiryCleanup {
    fn retry_published(self) -> bool {
        matches!(self, Self::RetryPublished | Self::RetryPublishedAfterSwitch)
    }
}

fn run_workflow(cleanup: ExpiryCleanup) {
    if !crate::slint_event_loop_test::enter() {
        return;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    let handle = runtime.handle().clone();
    let result = Rc::new(Cell::new(false));
    let finished = result.clone();
    slint::spawn_local(async move {
        let run = timeout(WAIT * 6, exercise(&handle, cleanup)).await;
        finished.set(run.is_ok());
        slint::quit_event_loop().unwrap();
    })
    .unwrap();
    slint::run_event_loop_until_quit().unwrap();
    assert!(
        result.get(),
        "the reauthentication and Send workflow did not finish"
    );
}

async fn exercise(runtime: &tokio::runtime::Handle, cleanup: ExpiryCleanup) {
    const BEFORE_EXPIRY: &str = "A draft before the catalog outage";
    const SUBMITTED: &str = "A message sent after signing in again";
    const AFTER_SUBMIT: &str = "A next edit while the ACK is held";

    let a = Server::start("reauth-send-a-token").await;
    let b = Server::start("reauth-send-b-token").await;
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
    profile
        .scope(async {
            store(&b1, &b).set_draft(SAME_ROOM, None, B_DRAFT).unwrap();
            let (dispatch, mut events, task) =
                account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                    ForegroundPorts::default()
                });
            let (original, view) = visit(&dispatch, &mut events, None, &a1, &a).await;

            let ui = Postroom::new().unwrap();
            slint::select_bundled_translation("en").unwrap();
            ui.window().set_size(PhysicalSize::new(640, 500));
            ui.show().unwrap();
            ui.window()
                .dispatch_event(WindowEvent::WindowActiveChanged(true));
            let accounts = Rc::new(ManagedAccounts::default());
            let workspace = RefCell::new(None::<ManagedWorkspace>);
            let shutdown = shutdown::Shutdown::default();
            #[cfg(target_os = "macos")]
            let file_drop = crate::media::FileDrop::new(
                &ui,
                &crate::Ui::default(),
                &tokio::sync::mpsc::unbounded_channel().0,
                &original.ports.navigation,
            );
            login_form::wire_managed(&ui, runtime, dispatch.clone(), accounts.login.clone());
            let render = |event| {
                assert!(
                    !matches!(event, Event::Failed(_)),
                    "unexpected account operation failure"
                );
                apply_managed_event(
                    &ui,
                    runtime,
                    &dispatch,
                    &mut workspace.borrow_mut(),
                    &shutdown,
                    &accounts,
                    event,
                    #[cfg(target_os = "macos")]
                    &file_drop,
                );
            };
            render(Event::Foreground(Some(original.clone())));
            render(Event::Snapshot(original.activation.clone(), view.clone()));

            let restoring = cleanup == ExpiryCleanup::RestoreFinalInput;
            if restoring {
                assert!(ui.get_draft().is_empty());
                assert!(
                    store(&a1, &a)
                        .try_draft(SAME_ROOM, None)
                        .unwrap()
                        .is_empty()
                );
            } else {
                ui.invoke_change_draft(BEFORE_EXPIRY.into(), false);
                // The UI forwards Edit asynchronously. Observe worker acceptance
                // before issuing a fence through the separate dispatcher route.
                let saved_view = super::snapshot(&mut events, &original, |view| {
                    view.draft.text == BEFORE_EXPIRY
                })
                .await;
                assert!(dispatch.check_drafts().await);
                assert_eq!(
                    store(&a1, &a).try_draft(SAME_ROOM, None).unwrap(),
                    BEFORE_EXPIRY
                );
                render(Event::Snapshot(original.activation.clone(), saved_view));
            }

            let mut expiry = a.hold_next_directory_401();
            assert!(dispatch.foreground(&original.activation, Command::Refresh(view.epoch)));
            expiry.arrived().await;
            if !restoring {
                profile.set_catalog_available(false);
            }
            a.begin_worker_retirement();
            expiry.release();
            // Wait for the worker to process the real 401 before restoring local I/O.
            let vacancy = loop {
                let frame = events.recv().await.unwrap();
                if matches!(frame, Event::Foreground(None)) {
                    break frame;
                }
                render(frame);
            };
            assert!(!dispatch.is_foreground(&original.activation));
            assert!(original.ports.slot.lock().unwrap().is_none());

            if restoring {
                // The old editor is still on screen, but the dispatcher has
                // already revoked its command route. Only the renderer's
                // normal handoff can carry this last input into the next visit.
                assert!(ui.get_signed_in());
                ui.invoke_change_draft(BEFORE_EXPIRY.into(), false);
            } else {
                assert!(FakeCatalog.index().is_err());
                profile.set_catalog_available(true);
            }
            if cleanup == ExpiryCleanup::FixtureRetry {
                // Isolate Send from deferred expiry cleanup in this scenario.
                assert_eq!(FakeCatalog.index().unwrap().active.as_ref(), Some(&a1));
                assert_eq!(FakeCatalog.forget(&a1).unwrap(), SessionRemoval::Removed);
            }
            render(vacancy);
            assert!(!ui.get_signed_in());
            assert!(workspace.borrow().is_none());
            assert_eq!(dispatch.check_drafts().await, !restoring);

            let mut pump = async |reason: &str, ready: &dyn Fn() -> bool| {
                timeout(WAIT, async {
                    loop {
                        while let Ok(event) = events.try_recv() {
                            render(event);
                        }
                        mock_elapsed_time(Duration::from_millis(32));
                        if ready() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for {reason}"));
            };

            // Wait for Accounts to publish the catalog and bind the vacant Login route.
            pump("the vacant Login route", &|| {
                !ui.get_signed_in()
                    && !ui.get_busy()
                    && ui.global::<Accounts>().get_rows().row_count() > 0
            })
            .await;
            let pending = |id: &str| PendingSend {
                pending_id: id.into(),
                channel_id: SAME_ROOM.into(),
                root_id: None,
                body: "Previously accepted editor payload".into(),
                file_ids: Vec::new(),
            };
            let (outgoing_a, outgoing_b) = (pending("before-401-a"), pending("before-401-b"));
            if cleanup.retry_published() {
                store(&a1, &a).record_send(&outgoing_a).unwrap();
                store(&b1, &b).record_send(&outgoing_b).unwrap();
            }
            let a_row_key = || {
                let rows = ui.global::<Accounts>().get_rows();
                rows.iter()
                    .find(|row| row.server.as_str() == a.origin)
                    .map(|row| row.key)
            };
            let old_row_key = a_row_key();
            let mut login = a.hold_next_login();
            ui.invoke_login(
                a.origin.as_str().into(),
                "fixture".into(),
                "synthetic-password".into(),
            );
            login.arrived().await;
            if cleanup == ExpiryCleanup::FixtureRetry {
                assert!(FakeCatalog.index().unwrap().active.is_none());
            }
            assert!(!ui.get_signed_in());
            let competing_selection = match cleanup {
                ExpiryCleanup::SelectOtherAccount | ExpiryCleanup::ReselectExpiredHandle => {
                    let before = FakeCatalog.index().unwrap();
                    assert_eq!(before.active.as_ref(), Some(&a1));
                    assert!(FakeCatalog.set_active(&b1).unwrap());
                    let chosen = if cleanup == ExpiryCleanup::ReselectExpiredHandle {
                        assert!(FakeCatalog.set_active(&a1).unwrap());
                        a1.clone()
                    } else {
                        b1.clone()
                    };
                    let selected = FakeCatalog.index().unwrap();
                    assert!(selected.active_revision > before.active_revision);
                    Some((chosen, selected.active_revision))
                }
                _ => None,
            };
            if cleanup.retry_published() {
                profile.fail_first_index_after_reauth();
            }
            login.release();

            if cleanup.retry_published() {
                pump(
                    "a fresh Login form on published A2 after the failed read",
                    &|| {
                        profile.observed_reauth_index_failure()
                            && !ui.get_signed_in()
                            && !ui.get_busy()
                            && !accounts.login.borrow().has_attempt()
                            && a_row_key().is_some_and(|key| Some(key) != old_row_key)
                    },
                )
                .await;
                assert!(workspace.borrow().is_none());
                let index = FakeCatalog.index().unwrap();
                assert_eq!(index.active.as_ref(), Some(&a2));
                assert_eq!(index.profiles, [a2.clone(), b1.clone()]);
                assert!(FakeCatalog.load(&a1).unwrap().is_none());
                assert_eq!(
                    store(&a2, &a).try_draft(SAME_ROOM, None).unwrap(),
                    BEFORE_EXPIRY
                );
                assert_eq!(
                    store(&a2, &a).pending_sends().unwrap(),
                    [outgoing_a.clone()]
                );

                let a3 = session_handle(1, 3);
                profile.allow_manual_login(
                    a3.clone(),
                    SavedSession {
                        login_session: true,
                        ..credentials(&a)
                    },
                );
                // Leave the form on its A2 projection while another instance changes the selection.
                let other_selected = cleanup == ExpiryCleanup::RetryPublishedAfterSwitch;
                if other_selected {
                    assert!(FakeCatalog.set_active(&b1).unwrap());
                }
                let revision = FakeCatalog.index().unwrap().active_revision;
                let mut retry = a.hold_next_login();
                ui.invoke_login(
                    a.origin.as_str().into(),
                    "fixture".into(),
                    "synthetic-password".into(),
                );
                retry.arrived().await;
                retry.release();
                pump("the A2 retry outcome", &|| {
                    !ui.get_busy()
                        && !accounts.login.borrow().has_attempt()
                        && if other_selected {
                            !ui.get_signed_in()
                        } else {
                            ui.get_signed_in()
                                && ui.get_selected_room().as_str() == SAME_ROOM
                                && ui.get_draft().as_str() == BEFORE_EXPIRY
                        }
                })
                .await;
                let index = FakeCatalog.index().unwrap();
                if other_selected {
                    assert!(workspace.borrow().is_none());
                    assert_eq!(index.active.as_ref(), Some(&b1));
                    assert_eq!(index.active_revision, revision);
                } else {
                    let owner = workspace.borrow();
                    let foreground = &owner.as_ref().unwrap().foreground;
                    assert_eq!(foreground.remembered.as_ref(), Some(&a2));
                    assert!(dispatch.is_foreground(&foreground.activation));
                    assert_ne!(
                        foreground.activation.worker_id(),
                        original.activation.worker_id()
                    );
                    assert_eq!(index.active.as_ref(), Some(&a2));
                }
                assert_eq!(index.profiles, [a2.clone(), b1.clone()]);
                assert!(FakeCatalog.load(&a3).unwrap().is_none());
                a.begin_worker_retirement();
                b.begin_worker_retirement();
                assert!(dispatch.stop(ExitMode::Save).await);
                assert!(task.await.unwrap().is_none());
                assert_eq!(
                    store(&a2, &a).try_draft(SAME_ROOM, None).unwrap(),
                    BEFORE_EXPIRY
                );
                assert_eq!(store(&a2, &a).pending_sends().unwrap(), [outgoing_a]);
                assert_eq!(store(&b1, &b).try_draft(SAME_ROOM, None).unwrap(), B_DRAFT);
                assert_eq!(store(&b1, &b).pending_sends().unwrap(), [outgoing_b]);
                ui.hide().unwrap();
                return;
            }

            if restoring {
                let panel = ui.global::<RetainedDrafts>();
                pump("the empty A2 editor and its retained-input action", &|| {
                    !ui.get_busy()
                        && ui.get_signed_in()
                        && ui.get_selected_room().as_str() == SAME_ROOM
                        && ui.get_draft().is_empty()
                        && panel.get_channel()
                })
                .await;
                assert_eq!(
                    workspace
                        .borrow()
                        .as_ref()
                        .unwrap()
                        .foreground
                        .remembered
                        .as_ref(),
                    Some(&a2)
                );
                assert!(FakeCatalog.load(&a1).unwrap().is_none());
                assert!(panel.get_restore_mode());
                assert!(!dispatch.check_drafts().await);

                ui.invoke_review_retained_draft(false);
                pump("Restore ready for the exact empty editor", &|| {
                    ui.get_retained_draft_open()
                        && panel.get_phase() == 1
                        && panel.get_can_restore()
                })
                .await;
                assert!(panel.get_body().is_empty());
                panel.invoke_finish(false);
                ui.invoke_close_retained_draft();
                pump("the previous review to close", &|| {
                    !ui.get_retained_draft_open() && panel.get_scope().is_empty()
                })
                .await;
                assert!(panel.get_channel());
                assert!(!dispatch.check_drafts().await);

                ui.invoke_review_retained_draft(false);
                pump("Restore ready again after reopening", &|| {
                    ui.get_retained_draft_open()
                        && panel.get_phase() == 1
                        && panel.get_can_restore()
                })
                .await;
                assert!(panel.invoke_restore());
                pump("the restored editor and dismissed panel", &|| {
                    ui.get_draft().as_str() == BEFORE_EXPIRY && !ui.get_retained_draft_open()
                })
                .await;
                assert!(!panel.get_channel());
                a.begin_worker_retirement();
                b.begin_worker_retirement();
                assert!(dispatch.stop(ExitMode::Save).await);
                assert!(task.await.unwrap().is_none());
                let saved = store(&a2, &a);
                assert_eq!(saved.try_draft(SAME_ROOM, None).unwrap(), BEFORE_EXPIRY);
                assert!(saved.pending_sends().unwrap().is_empty());
                assert_eq!(store(&b1, &b).try_draft(SAME_ROOM, None).unwrap(), B_DRAFT);
                ui.hide().unwrap();
                return;
            }

            pump("A's reauthenticated editor or Login failure", &|| {
                !ui.get_busy()
                    && if ui.get_signed_in() {
                        ui.get_server_address().as_str() == a.origin
                            && ui.get_selected_room().as_str() == SAME_ROOM
                            && ui.get_draft().as_str() == BEFORE_EXPIRY
                    } else {
                        !ui.get_error_text().is_empty()
                    }
            })
            .await;
            if let Some((chosen, revision)) = competing_selection {
                assert!(!ui.get_signed_in());
                assert!(workspace.borrow().is_none());
                let index = FakeCatalog.index().unwrap();
                assert_eq!(index.active.as_ref(), Some(&chosen));
                assert_eq!(index.active_revision, revision);
                assert!(FakeCatalog.load(&a1).unwrap().is_some());
                assert!(FakeCatalog.load(&a2).unwrap().is_none());
                assert_eq!(
                    store(&a1, &a).try_draft(SAME_ROOM, None).unwrap(),
                    BEFORE_EXPIRY
                );
                assert_eq!(store(&b1, &b).try_draft(SAME_ROOM, None).unwrap(), B_DRAFT);
                a.begin_worker_retirement();
                b.begin_worker_retirement();
                assert!(dispatch.stop(ExitMode::Save).await);
                assert!(task.await.unwrap().is_none());
                ui.hide().unwrap();
                return;
            }
            assert!(
                ui.get_signed_in(),
                "Login failed after storage recovered: {}",
                ui.get_error_text()
            );
            assert_eq!(FakeCatalog.index().unwrap().active.as_ref(), Some(&a2));
            assert!(FakeCatalog.load(&a1).unwrap().is_none());
            let visit = workspace
                .borrow()
                .as_ref()
                .unwrap()
                .foreground
                .activation
                .clone();
            assert_ne!(visit.worker_id(), original.activation.worker_id());
            assert!(dispatch.is_foreground(&visit));

            ui.invoke_change_draft(SUBMITTED.into(), false);
            pump("the outgoing draft", &|| {
                ui.get_draft().as_str() == SUBMITTED
            })
            .await;
            let mut ack = a.hold_next_ack();
            ui.invoke_send_post(SUBMITTED.into());
            ack.arrived().await;
            a.assert_posts(&[SUBMITTED]);
            b.assert_posts(&[]);
            let pending = store(&a2, &a).pending_sends().unwrap();
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].body, SUBMITTED);
            pump("the pending attempt", &|| {
                ui.get_channel_delivery().attempt.as_str() == pending[0].pending_id
            })
            .await;

            ui.invoke_change_draft(AFTER_SUBMIT.into(), false);
            pump("the newer edit before ACK", &|| {
                ui.get_draft().as_str() == AFTER_SUBMIT
            })
            .await;
            ack.release();
            pump("the applied ACK", &|| {
                ui.get_channel_delivery().attempt.is_empty()
            })
            .await;
            assert_eq!(ui.get_draft().as_str(), AFTER_SUBMIT);
            a.begin_worker_retirement();
            b.begin_worker_retirement();
            assert!(dispatch.stop(ExitMode::Save).await);
            assert!(task.await.unwrap().is_none());

            let saved = store(&a2, &a);
            assert_eq!(saved.try_draft(SAME_ROOM, None).unwrap(), AFTER_SUBMIT);
            assert!(saved.pending_sends().unwrap().is_empty());
            assert_eq!(store(&b1, &b).try_draft(SAME_ROOM, None).unwrap(), B_DRAFT);
            ui.hide().unwrap();
        })
        .await;
    let expected: &[&str] = match cleanup {
        ExpiryCleanup::FixtureRetry | ExpiryCleanup::ApplicationRetry => &[SUBMITTED],
        ExpiryCleanup::SelectOtherAccount
        | ExpiryCleanup::ReselectExpiredHandle
        | ExpiryCleanup::RetryPublished
        | ExpiryCleanup::RetryPublishedAfterSwitch
        | ExpiryCleanup::RestoreFinalInput => &[],
    };
    a.finish_and_assert_posts(expected).await;
    b.finish_and_assert_posts(&[]).await;
}
