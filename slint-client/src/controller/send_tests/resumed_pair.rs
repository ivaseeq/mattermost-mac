use super::super::{
    WAIT,
    account_switch::{SAME_ROOM, SAME_USER, Server},
    credentials::{FakeCatalog, SharedProfile},
    session_handle,
};
use crate::{
    Handoff, Sender, StartupAdmission, WorkspaceOwnership,
    account_dispatch::{self, Event, StopOutcome},
    controller::{
        self, Command, Snapshot,
        runtime::{ForegroundPorts, TransferredOwner},
        session_binding::Catalog,
    },
    draft_io::{DraftFence, ExitMode},
    startup_handoff_selection,
    workspace::{Destination, Draft},
};
use local_state::{SavedSession, SessionHandle};
use std::sync::Arc;
use tokio::{sync::mpsc, time::timeout};

pub(in crate::controller::send_tests) struct ResumedPair {
    pub(in crate::controller::send_tests) profile: SharedProfile,
    pub(in crate::controller::send_tests) a: SessionHandle,
    pub(in crate::controller::send_tests) b: SessionHandle,
    pub(in crate::controller::send_tests) ownership: WorkspaceOwnership,
    pub(in crate::controller::send_tests) commands: Sender,
    pub(in crate::controller::send_tests) ports: ForegroundPorts,
    pub(in crate::controller::send_tests) view: Arc<Snapshot>,
}

/// Seed remembered credentials without opening either account's draft store.
pub(in crate::controller::send_tests) async fn resume_pair(
    a: &Server,
    b: &Server,
    observe_detach: impl FnOnce(&TransferredOwner) + Send + 'static,
) -> ResumedPair {
    assert_ne!(a.origin, b.origin);
    let saved = |server: &Server| SavedSession {
        server: server.origin.clone(),
        user_id: SAME_USER.into(),
        token: server.token.into(),
        login_session: false,
    };
    let a_handle = session_handle(1, 1);
    let b_handle = session_handle(2, 1);
    let profile = SharedProfile::new(vec![
        (a_handle.clone(), saved(a)),
        (b_handle.clone(), saved(b)),
    ]);
    profile
        .scope(async { assert!(FakeCatalog.set_active(&a_handle).unwrap()) })
        .await;

    let (ownership, commands, ports, view) = resume_legacy(&profile, a, observe_detach).await;
    ResumedPair {
        profile,
        a: a_handle,
        b: b_handle,
        ownership,
        commands,
        ports,
        view,
    }
}

async fn resume_legacy(
    profile: &SharedProfile,
    server: &Server,
    observe_detach: impl FnOnce(&TransferredOwner) + Send + 'static,
) -> (WorkspaceOwnership, Sender, ForegroundPorts, Arc<Snapshot>) {
    let (commands, requests) = mpsc::unbounded_channel();
    let (publish, mut views) = mpsc::unbounded_channel::<Arc<Snapshot>>();
    let ports = ForegroundPorts::default();
    let source = ports.clone();
    let worker = profile.spawn(async move {
        let owner = controller::run(
            requests,
            move |view| {
                let _ = publish.send(view);
            },
            source.slot,
            source.navigation,
            source.visibility,
            source.posting_visibility,
            source.draft_display,
            mpsc::channel(1).0,
        )
        .await;
        if let Some(owner) = owner.as_ref() {
            observe_detach(owner);
        }
        owner
    });
    assert!(commands.send(Command::Resume).is_ok());
    let view = timeout(WAIT, async {
        loop {
            let view = views.recv().await.expect("legacy controller stopped");
            if view.signed_in
                && !view.busy
                && view.server == server.origin
                && view.selection.room.as_deref() == Some(SAME_ROOM)
            {
                break view;
            }
        }
    })
    .await
    .expect("selected fixture account did not resume");

    (WorkspaceOwnership::new(worker), commands, ports, view)
}

async fn single_remembered(server: &Server) -> (SharedProfile, SessionHandle) {
    let handle = session_handle(1, 1);
    let profile = SharedProfile::new(vec![(
        handle.clone(),
        SavedSession {
            server: server.origin.clone(),
            user_id: SAME_USER.into(),
            token: server.token.into(),
            login_session: false,
        },
    )]);
    profile
        .scope(async { assert!(FakeCatalog.set_active(&handle).unwrap()) })
        .await;
    (profile, handle)
}

#[tokio::test]
async fn ordinary_resume_with_one_remembered_account_can_reach_add_wiring() {
    use slint::ComponentHandle;

    i_slint_backend_testing::init_no_event_loop();
    timeout(WAIT * 4, async {
        let server = Server::start("ordinary-add-source-token").await;
        let (profile, handle) = single_remembered(&server).await;
        let (ownership, commands, ports, view) = resume_legacy(&profile, &server, |_| {}).await;
        assert!(crate::startup_handoff_ready(&view, false));
        profile
            .scope(async {
                let index = FakeCatalog.index().unwrap();
                assert_eq!(index.active.as_ref(), Some(&handle));
                assert_eq!(index.profiles, [handle.clone()]);
                assert!(crate::startup_handoff_allowed(&view, false).await);
                let other_generation = Snapshot {
                    resumed_remembered: Some(session_handle(1, 2)),
                    ..view.as_ref().clone()
                };
                assert!(!crate::startup_handoff_allowed(&other_generation, false).await);

                let (dispatch, mut events, task) =
                    account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                        ForegroundPorts::default()
                    });
                let Handoff::Adopted(activation) = ownership
                    .transfer(
                        &tokio::runtime::Handle::current(),
                        commands.clone(),
                        dispatch.clone(),
                        view.epoch,
                    )
                    .await
                    .unwrap()
                else {
                    panic!("could not transfer the remembered source for Add");
                };
                assert!(commands.is_closed());
                assert!(ports.slot.lock().unwrap().is_none());
                let Some(Event::Foreground(Some(active))) = events.recv().await else {
                    panic!("the remembered source did not become the foreground owner");
                };
                assert_eq!(active.activation, activation);
                assert_eq!(active.handle, handle);

                let ui = crate::Postroom::new().unwrap();
                let workspace = active.into();
                let accounts = crate::ManagedAccounts::default();
                let refresh = accounts
                    .begin_refresh(&ui, &dispatch, Some(&workspace))
                    .unwrap();
                let (refresh, verified) = refresh.read().await;
                accounts.publish_refresh(&ui, &dispatch, refresh, verified);
                assert!(ui.global::<crate::Accounts>().get_can_add());
                let unchanged = FakeCatalog.index().unwrap();
                assert_eq!(unchanged.active.as_ref(), Some(&handle));
                assert_eq!(unchanged.active_revision, index.active_revision);
                assert_eq!(unchanged.profiles, [handle]);
                assert!(dispatch.stop(ExitMode::Save).await);
                assert!(task.await.unwrap().is_none());
            })
            .await;
        server.finish_and_assert_posts(&[]).await;
    })
    .await
    .expect("single-account resume timed out");
}

async fn stop_legacy(ownership: &WorkspaceOwnership, commands: &Sender) {
    assert!(commands.send(Command::Shutdown(ExitMode::Save)).is_ok());
    let crate::WorkspaceOwner::Legacy(Some(worker)) = ownership.take_for_shutdown().await else {
        panic!("ordinary resume unexpectedly changed the source owner");
    };
    assert!(worker.await.unwrap().is_none());
}

#[tokio::test]
async fn ordinary_resume_with_changed_selection_keeps_only_the_source_owner() {
    timeout(WAIT * 4, async {
        let a = Server::start("stale-startup-a-token").await;
        let b = Server::start("stale-startup-b-token").await;
        let pair = resume_pair(&a, &b, |_| panic!("a stale startup must not detach A")).await;
        pair.profile
            .scope(async {
                let Ok(Some(StartupAdmission::Remembered(selection))) =
                    startup_handoff_selection(&pair.view, false).await
                else {
                    panic!("ordinary startup did not admit its remembered account");
                };
                let destination = pair.view.selection.destination(false).unwrap();
                let draft = Draft {
                    text: "last draft in the original startup owner".into(),
                    edit: pair.view.draft.edit + 1,
                };
                assert!(
                    pair.commands
                        .send(Command::Edit(pair.view.epoch, destination, draft.clone()))
                        .is_ok()
                );

                assert!(FakeCatalog.set_active(&pair.b).unwrap());
                let (dispatch, _events, task) =
                    account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                        ForegroundPorts::default()
                    });
                assert!(matches!(
                    pair.ownership
                        .transfer_checked(
                            &tokio::runtime::Handle::current(),
                            pair.commands.clone(),
                            dispatch.clone(),
                            pair.view.epoch,
                            Some(selection),
                        )
                        .await
                        .unwrap(),
                    Handoff::Legacy
                ));
                assert!(dispatch.stop(ExitMode::Save).await);
                assert!(task.await.unwrap().is_none());
                assert!(!pair.commands.is_closed());
                assert_eq!(
                    pair.ports
                        .slot
                        .lock()
                        .unwrap()
                        .as_ref()
                        .map(|(_, epoch)| *epoch),
                    Some(pair.view.epoch)
                );
                stop_legacy(&pair.ownership, &pair.commands).await;
                assert_eq!(FakeCatalog.index().unwrap().active, Some(pair.b.clone()));
                let saved = FakeCatalog
                    .open_local_state(&pair.a, &a.origin, SAME_USER)
                    .unwrap()
                    .unwrap();
                assert_eq!(saved.try_draft(SAME_ROOM, None).unwrap(), draft.text);
            })
            .await;
        a.finish_and_assert_posts(&[]).await;
        b.finish_and_assert_posts(&[]).await;
    })
    .await
    .expect("stale startup ownership check timed out");
}

#[tokio::test]
async fn startup_handoff_recovery_clears_only_the_handoff_warning() {
    use crate::controller::{Controller, OWNER_HANDOFF_WARNING, OwnerTransferReply};

    const DRAFT_WARNING: &str = "Couldn’t read this draft from disk.";
    let handle = session_handle(1, 1);
    let profile = SharedProfile::new(vec![(
        handle.clone(),
        SavedSession {
            server: "http://127.0.0.1:8123/".into(),
            user_id: SAME_USER.into(),
            token: "unused-test-token".into(),
            login_session: false,
        },
    )]);
    profile
        .scope(async {
            assert!(FakeCatalog.set_active(&handle).unwrap());
            let index = FakeCatalog.index().unwrap();
            for other in ["", DRAFT_WARNING] {
                let mut controller = Controller {
                    storage_error: other.into(),
                    ..Default::default()
                };
                profile.set_index_available(false);
                assert!(matches!(
                    controller.prepare_owner_handoff(&handle, &index),
                    OwnerTransferReply::CatalogUnavailable
                ));
                let error = controller.snapshot().error;
                assert!(error.lines().any(|line| line == OWNER_HANDOFF_WARNING));
                assert_eq!(
                    error.lines().any(|line| line == DRAFT_WARNING),
                    !other.is_empty()
                );

                profile.set_index_available(true);
                assert!(matches!(
                    controller.prepare_owner_handoff(&handle, &index),
                    OwnerTransferReply::Accepted
                ));
                assert_eq!(controller.snapshot().error, other);
            }
        })
        .await;
}

#[tokio::test]
async fn startup_handoff_catalog_recovery_adopts_only_the_original_writer() {
    check_startup_catalog_recovery(false).await;
}

#[tokio::test]
async fn startup_handoff_catalog_recovery_refuses_a_replaced_generation() {
    check_startup_catalog_recovery(true).await;
}

async fn check_startup_catalog_recovery(replace_generation: bool) {
    timeout(WAIT * 4, async {
        let a = Server::start("startup-retry-source-token").await;
        let b = Server::start("startup-retry-neighbor-token").await;
        let (detached, mut writer) = tokio::sync::oneshot::channel();
        let pair = resume_pair(&a, &b, move |owner| {
            detached.send(owner.pause_drafts_for_test()).unwrap();
        })
        .await;
        pair.profile
            .scope(async {
                let runtime = tokio::runtime::Handle::current();
                // The neighboring credential fails after the index read succeeds.
                pair.profile.fail_next_load(pair.b.clone());
                assert!(startup_handoff_selection(&pair.view, false).await.is_err());
                let Ok(Some(StartupAdmission::Remembered(index))) =
                    startup_handoff_selection(&pair.view, false).await
                else {
                    panic!("recovered credential was not admitted");
                };
                let (dispatch, mut events, task) = account_dispatch::spawn(
                    |_, _, _| async { panic!("startup must transfer the original controller") },
                    |_| ForegroundPorts::default(),
                );
                pair.profile.set_index_available(false);
                assert!(matches!(
                    pair.ownership
                        .transfer_checked(
                            &runtime,
                            pair.commands.clone(),
                            dispatch.clone(),
                            pair.view.epoch,
                            Some(index.clone()),
                        )
                        .await
                        .unwrap(),
                    Handoff::RetryCatalog
                ));
                assert!(!pair.commands.is_closed());
                assert!(pair.ports.slot.lock().unwrap().is_some());
                assert!(matches!(
                    writer.try_recv(),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                ));
                pair.profile.set_index_available(true);

                if replace_generation {
                    assert_eq!(
                        FakeCatalog.forget(&pair.a).unwrap(),
                        local_state::SessionRemoval::Removed,
                    );
                    let replacement = session_handle(1, 2);
                    pair.profile.remember_after_expiry(
                        replacement.clone(),
                        SavedSession {
                            server: a.origin.clone(),
                            user_id: SAME_USER.into(),
                            token: a.token.into(),
                            login_session: false,
                        },
                    );
                    assert!(FakeCatalog.set_active(&replacement).unwrap());
                    assert!(matches!(
                        startup_handoff_selection(&pair.view, false).await,
                        Ok(None)
                    ));
                    assert!(matches!(
                        writer.try_recv(),
                        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                    ));
                    assert!(dispatch.exit_scope(None).is_some());
                    stop_legacy(&pair.ownership, &pair.commands).await;
                    assert_eq!(FakeCatalog.index().unwrap().active, Some(replacement));
                } else {
                    let Ok(Some(StartupAdmission::Remembered(recovered))) =
                        startup_handoff_selection(&pair.view, false).await
                    else {
                        panic!("recovered index was not admitted");
                    };
                    assert!(controller::same_startup_selection(&index, &recovered));
                    let Handoff::Adopted(activation) = pair
                        .ownership
                        .transfer_checked(
                            &runtime,
                            pair.commands.clone(),
                            dispatch.clone(),
                            pair.view.epoch,
                            Some(recovered),
                        )
                        .await
                        .unwrap()
                    else {
                        panic!("recovered startup did not take ownership");
                    };
                    let Some(Event::Foreground(Some(visit))) = events.recv().await else {
                        panic!("retry did not publish the owner");
                    };
                    assert_eq!(visit.activation, activation);
                    assert_eq!(visit.handle, pair.a);
                    assert!(pair.commands.is_closed());
                    let (release, fence) = writer.await.unwrap();
                    assert!(!dispatch.check_drafts().await);
                    release.send(()).unwrap();
                    assert!(dispatch.check_drafts().await);
                    assert!(matches!(fence.try_recv(), Ok(DraftFence::Saved)));
                }
                assert!(dispatch.stop(ExitMode::Save).await);
                assert!(task.await.unwrap().is_none());
            })
            .await;
        a.finish_and_assert_posts(&[]).await;
        b.finish_and_assert_posts(&[]).await;
    })
    .await
    .expect("startup catalog retry timed out");
}

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered account controls"]
fn changed_generation_after_detach_recovers_the_draft_through_accounts_switch() {
    use crate::{Accounts, Postroom, ReaderRoute, UiState, shutdown, wire_managed_accounts};
    use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
    use slint::{ComponentHandle, Model, PhysicalSize, platform::WindowEvent};
    use std::{cell::Cell, rc::Rc, sync::Mutex, time::Duration};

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
    let complete = Rc::new(Cell::new(false));
    let finished = complete.clone();
    slint::spawn_local(async move {
        timeout(WAIT * 4, async {
            let a = Server::start("changed-generation-source-token").await;
            let b = Server::start("changed-generation-peer-token").await;
            let (detached, observed) = tokio::sync::oneshot::channel();
            let (release, proceed) = std::sync::mpsc::channel();
            let pair = resume_pair(&a, &b, move |_| {
                let _ = detached.send(());
                proceed
                    .recv_timeout(WAIT)
                    .expect("replacement did not release adoption");
            })
            .await;
            pair.profile
                .scope(async {
                    let Ok(Some(StartupAdmission::Remembered(selection))) =
                        startup_handoff_selection(&pair.view, false).await
                    else {
                        panic!("ordinary startup did not admit its remembered account");
                    };
                    let last = Draft {
                        text: "last editor input before transferring ownership".into(),
                        edit: pair.view.draft.edit + 1,
                    };
                    assert!(
                        pair.commands
                            .send(Command::Edit(
                                pair.view.epoch,
                                pair.view.selection.destination(false).unwrap(),
                                last.clone(),
                            ))
                            .is_ok()
                    );
                    let (dispatch, events, task) =
                        account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                            ForegroundPorts::default()
                        });
                    let transfer = pair.ownership.transfer_checked(
                        &tokio::runtime::Handle::current(),
                        pair.commands.clone(),
                        dispatch.clone(),
                        pair.view.epoch,
                        Some(selection),
                    );
                    observed.await.unwrap();
                    assert!(pair.commands.is_closed());
                    assert!(pair.ports.slot.lock().unwrap().is_none());

                    assert_eq!(
                        FakeCatalog.forget(&pair.a).unwrap(),
                        local_state::SessionRemoval::Removed
                    );
                    let renewed = session_handle(1, 2);
                    pair.profile.remember_after_expiry(
                        renewed.clone(),
                        SavedSession {
                            server: a.origin.clone(),
                            user_id: SAME_USER.into(),
                            token: a.token.into(),
                            login_session: false,
                        },
                    );
                    assert!(FakeCatalog.set_active(&renewed).unwrap());
                    release.send(()).unwrap();

                    assert!(matches!(transfer.await.unwrap(), Handoff::Vacant));
                    let ui = Postroom::new().unwrap();
                    slint::select_bundled_translation("en").unwrap();
                    ui.window().set_size(PhysicalSize::new(640, 500));
                    ui.show().unwrap();
                    ui.window()
                        .dispatch_event(WindowEvent::WindowActiveChanged(true));
                    let source = Arc::new(Mutex::new(UiState {
                        view: pair.view.clone(),
                        ..Default::default()
                    }));
                    #[cfg(target_os = "macos")]
                    let file_drop = crate::media::FileDrop::new(
                        &ui,
                        &source,
                        &pair.commands,
                        &pair.ports.navigation,
                    );
                    assert!(
                        wire_managed_accounts(
                            &ui,
                            &handle,
                            dispatch.clone(),
                            events,
                            Rc::new(shutdown::Shutdown::default()),
                            ReaderRoute::default(),
                            None,
                            (&source, &pair.ports),
                            #[cfg(target_os = "macos")]
                            &file_drop,
                        )
                        .await
                    );
                    let controls = ui.global::<Accounts>();
                    while controls.get_busy() || controls.get_rows().row_count() == 0 {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    assert!(!ui.get_signed_in());
                    assert_eq!(controls.get_rows().row_count(), 1);
                    let row = controls.get_rows().row_data(0).unwrap();
                    assert_eq!(row.server.as_str(), a.origin);
                    assert!(!row.active);
                    assert!(!controls.get_can_add());
                    let action = |name: &str| {
                        ElementHandle::find_by_accessible_label(&ui, name)
                            .find(|element| {
                                element.accessible_role() == Some(AccessibleRole::Button)
                            })
                            .unwrap_or_else(|| panic!("missing account action {name}"))
                    };
                    mock_elapsed_time(Duration::from_millis(35));
                    let accounts = action("Accounts…");
                    assert_eq!(accounts.accessible_enabled(), Some(true));
                    accounts.invoke_accessible_default_action();
                    mock_elapsed_time(Duration::from_millis(35));
                    assert!(ui.get_accounts_open());
                    action(&format!("{} · @{} · {}", row.label, row.login, row.server))
                        .invoke_accessible_default_action();
                    let switch = action("Switch");
                    assert_eq!(switch.accessible_enabled(), Some(true));
                    switch.invoke_accessible_default_action();
                    while !ui.get_signed_in() || ui.get_draft().as_str() != last.text {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    assert_eq!(ui.get_server_address().as_str(), a.origin);
                    assert_eq!(ui.get_draft().as_str(), last.text);
                    assert_eq!(FakeCatalog.index().unwrap().active.as_ref(), Some(&renewed));
                    assert!(FakeCatalog.load(&pair.b).unwrap().is_some());
                    assert!(FakeCatalog.load(&pair.a).unwrap().is_none());
                    assert!(dispatch.stop(ExitMode::Save).await);
                    assert!(task.await.unwrap().is_none());
                    ui.hide().unwrap();
                })
                .await;
            a.finish_and_assert_posts(&[]).await;
            b.finish_and_assert_posts(&[]).await;
        })
        .await
        .expect("replacement through Accounts timed out");
        finished.set(true);
        slint::quit_event_loop().unwrap();
    })
    .unwrap();
    slint::run_event_loop_until_quit().unwrap();
    assert!(complete.get());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn generation_changed_after_adoption_read_cannot_publish_the_old_workspace() {
    timeout(WAIT * 4, async {
        let a = Server::start("adopt-commit-a-token").await;
        let b = Server::start("adopt-commit-b-token").await;
        let (detached, observed_detach) = tokio::sync::oneshot::channel();
        let (release_detach, resume_adopt) = std::sync::mpsc::channel();
        let pair = resume_pair(&a, &b, move |_| {
            let _ = detached.send(());
            resume_adopt
                .recv_timeout(WAIT)
                .expect("adoption did not start");
        })
        .await;
        pair.profile
            .scope(async {
                let Ok(Some(StartupAdmission::Remembered(selection))) =
                    startup_handoff_selection(&pair.view, false).await
                else {
                    panic!("ordinary startup did not admit its remembered account");
                };
                let draft = Draft {
                    text: "last editor input before the adoption commit".into(),
                    edit: pair.view.draft.edit + 1,
                };
                assert!(
                    pair.commands
                        .send(Command::Edit(
                            pair.view.epoch,
                            pair.view.selection.destination(false).unwrap(),
                            draft.clone(),
                        ))
                        .is_ok()
                );
                let (dispatch, mut events, task) =
                    account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                        ForegroundPorts::default()
                    });
                let transfer = pair.ownership.transfer_checked(
                    &tokio::runtime::Handle::current(),
                    pair.commands.clone(),
                    dispatch.clone(),
                    pair.view.epoch,
                    Some(selection),
                );
                observed_detach.await.unwrap();
                let (read, observed_read) = tokio::sync::oneshot::channel();
                let (release_read, resume_commit) = std::sync::mpsc::channel();
                pair.profile.after_next_index_snapshot(move || {
                    let _ = read.send(());
                    resume_commit
                        .recv_timeout(WAIT)
                        .expect("commit did not resume");
                });
                release_detach.send(()).unwrap();
                observed_read.await.unwrap();

                assert_eq!(
                    FakeCatalog.forget(&pair.a).unwrap(),
                    local_state::SessionRemoval::Removed
                );
                let renewed = session_handle(1, 2);
                pair.profile.remember_after_expiry(
                    renewed.clone(),
                    SavedSession {
                        server: a.origin.clone(),
                        user_id: SAME_USER.into(),
                        token: a.token.into(),
                        login_session: false,
                    },
                );
                assert!(FakeCatalog.set_active(&renewed).unwrap());
                release_read.send(()).unwrap();

                assert!(matches!(transfer.await.unwrap(), Handoff::Vacant));
                assert!(matches!(events.recv().await, Some(Event::Foreground(None))));
                assert!(
                    events.try_recv().is_err(),
                    "stale worker published a workspace"
                );
                assert!(dispatch.exit_scope(None).is_some());
                let saved = FakeCatalog
                    .open_local_state(&renewed, &a.origin, SAME_USER)
                    .unwrap()
                    .unwrap();
                assert_eq!(saved.try_draft(SAME_ROOM, None).unwrap(), draft.text);
                assert!(FakeCatalog.load(&pair.b).unwrap().is_some());
                assert!(dispatch.stop(ExitMode::Save).await);
                assert!(task.await.unwrap().is_none());
            })
            .await;
        a.finish_and_assert_posts(&[]).await;
        b.finish_and_assert_posts(&[]).await;
    })
    .await
    .expect("adoption commit race timed out");
}

#[tokio::test]
async fn resumed_pair_transfers_the_original_writer_before_any_switch() {
    timeout(WAIT * 4, async {
        let a = Server::start("transfer-pair-a-token").await;
        let b = Server::start("transfer-pair-b-token").await;
        let (paused, writer) = tokio::sync::oneshot::channel();
        let pair = resume_pair(&a, &b, move |owner| {
            paused.send(owner.pause_drafts_for_test()).unwrap();
        })
        .await;

        pair.profile
            .scope(async {
                let before = FakeCatalog.index().unwrap();
                assert_eq!(before.active.as_ref(), Some(&pair.a));
                assert_eq!(before.profiles, [pair.a.clone(), pair.b.clone()]);
                let (dispatch, mut events, task) = account_dispatch::spawn(
                    |_, _, _| async { panic!("handoff must not verify or start another account") },
                    |_| ForegroundPorts::default(),
                );
                let Handoff::Adopted(activation) = pair
                    .ownership
                    .transfer(
                        &tokio::runtime::Handle::current(),
                        pair.commands.clone(),
                        dispatch.clone(),
                        pair.view.epoch,
                    )
                    .await
                    .unwrap()
                else {
                    panic!("the original owner was not adopted");
                };
                assert!(pair.commands.is_closed());
                assert!(pair.ports.slot.lock().unwrap().is_none());
                let Some(Event::Foreground(Some(visit))) = events.recv().await else {
                    panic!("adoption did not publish its foreground");
                };
                assert_eq!(visit.activation, activation);
                assert_eq!(visit.handle, pair.a);
                assert!(dispatch.is_foreground(&activation));

                // The dispatcher sees the very writer paused before adoption.
                let (release, fence) = writer.await.unwrap();
                assert!(!dispatch.check_drafts().await);
                release.send(()).unwrap();
                assert!(dispatch.check_drafts().await);
                assert!(matches!(fence.try_recv(), Ok(DraftFence::Saved)));

                let after = FakeCatalog.index().unwrap();
                assert_eq!(after.active, before.active);
                assert_eq!(after.active_revision, before.active_revision);
                assert_eq!(after.profiles, before.profiles);
                assert!(dispatch.stop(ExitMode::Save).await);
                assert!(task.await.unwrap().is_none());
            })
            .await;
        a.finish_and_assert_posts(&[]).await;
        b.finish_and_assert_posts(&[]).await;
    })
    .await
    .expect("resumed pair handoff timed out");
}

#[tokio::test]
async fn managed_quit_retries_after_the_transferred_writer_fence_times_out() {
    timeout(WAIT * 4, async {
        let a = Server::start("quit-writer-a-token").await;
        let b = Server::start("quit-writer-b-token").await;
        let (paused, writer) = tokio::sync::oneshot::channel();
        let pair = resume_pair(&a, &b, move |owner| {
            paused.send(owner.pause_drafts_for_test()).unwrap();
        })
        .await;

        pair.profile
            .scope(async {
                let before = FakeCatalog.index().unwrap();
                assert_eq!(before.active.as_ref(), Some(&pair.a));
                assert_eq!(before.profiles, [pair.a.clone(), pair.b.clone()]);
                let saved_a = FakeCatalog
                    .open_local_state(&pair.a, &a.origin, SAME_USER)
                    .unwrap()
                    .unwrap();
                let mut saved_b = FakeCatalog
                    .open_local_state(&pair.b, &b.origin, SAME_USER)
                    .unwrap()
                    .unwrap();
                saved_b.set_draft(SAME_ROOM, None, "B's draft").unwrap();
                let (dispatch, mut events, task) = account_dispatch::spawn(
                    |_, _, _| async { panic!("handoff must not verify or start another account") },
                    |_| ForegroundPorts::default(),
                );
                let Handoff::Adopted(activation) = pair
                    .ownership
                    .transfer(
                        &tokio::runtime::Handle::current(),
                        pair.commands.clone(),
                        dispatch.clone(),
                        pair.view.epoch,
                    )
                    .await
                    .unwrap()
                else {
                    panic!("the original owner was not adopted");
                };
                assert!(pair.commands.is_closed());
                assert!(pair.ports.slot.lock().unwrap().is_none());
                let Some(Event::Foreground(Some(visit))) = events.recv().await else {
                    panic!("adoption did not publish its foreground");
                };
                assert_eq!(visit.activation, activation);
                assert_eq!(visit.handle, pair.a);
                assert!(dispatch.is_foreground(&activation));

                // Pause was queued before adoption, so the accepted Edit cannot
                // reach disk while either exit check is waiting for its fence.
                let (release, fence) = writer.await.unwrap();
                let view = loop {
                    if let Event::Snapshot(current, view) = events.recv().await.unwrap()
                        && current == activation
                        && view.selection.room.as_deref() == Some(SAME_ROOM)
                        && !view.busy
                    {
                        break view;
                    }
                };
                let last = Draft {
                    text: "last editor text before retrying Quit".into(),
                    edit: view.draft.edit + 1,
                };
                assert!(dispatch.foreground(
                    &activation,
                    Command::Edit(
                        view.epoch,
                        view.selection.destination(false).unwrap(),
                        last.clone(),
                    ),
                ));
                loop {
                    if let Event::Snapshot(current, view) = events.recv().await.unwrap()
                        && current == activation
                        && view.draft.edit == last.edit
                        && view.draft.text == last.text
                    {
                        break;
                    }
                }
                assert!(
                    !dispatch.check_drafts().await,
                    "draft check succeeded while the original writer was paused"
                );
                let scope = dispatch.exit_scope(Some(&activation)).unwrap();
                assert_eq!(
                    dispatch.stop_scoped_outcome(scope, ExitMode::Save).await,
                    StopOutcome::Failed,
                    "Save must refuse to stop while the accepted Edit is held"
                );
                assert!(dispatch.exit_scope(Some(&activation)) == Some(scope));
                assert!(saved_a.try_draft(SAME_ROOM, None).unwrap().is_empty());
                assert!(matches!(
                    fence.try_recv(),
                    Err(std::sync::mpsc::TryRecvError::Empty)
                ));

                release.send(()).unwrap();
                assert!(
                    dispatch.check_drafts().await,
                    "the transferred writer did not confirm Save after release"
                );
                assert!(matches!(fence.try_recv(), Ok(DraftFence::Saved)));

                // Try again uses Save for the same visit, without submitting a message.
                assert_eq!(
                    dispatch.stop_scoped_outcome(scope, ExitMode::Save).await,
                    StopOutcome::Stopped
                );
                assert!(task.await.unwrap().is_none());
                assert_eq!(saved_a.try_draft(SAME_ROOM, None).unwrap(), last.text);
                assert_eq!(saved_b.try_draft(SAME_ROOM, None).unwrap(), "B's draft");

                let after = FakeCatalog.index().unwrap();
                assert_eq!(after.active, before.active);
                assert_eq!(after.active_revision, before.active_revision);
                assert_eq!(after.profiles, before.profiles);
            })
            .await;
        a.finish_and_assert_posts(&[]).await;
        b.finish_and_assert_posts(&[]).await;
    })
    .await
    .expect("managed Quit did not complete after releasing the transferred writer");
}
