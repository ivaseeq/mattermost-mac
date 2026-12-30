use super::*;
use crate::{
    Postroom, UiState,
    controller::{ShutdownTestProfile, set_shared_active_if},
    draft_io::DraftWriter,
    shutdown::{self, DrainError},
    workspace::{Destination, Draft},
};
use local_state::{LocalState, PendingSend, SavedSession};
use std::{cell::Cell, collections::HashMap, rc::Rc, sync::atomic::AtomicBool};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Recovery {
    Catalog,
    Save,
    Discard,
}

#[test]
fn system_quit_drains_a_before_retrying_failed_add_rollback() {
    exercise_system_quit(Recovery::Catalog);
}

#[test]
fn system_quit_retries_add_rollback_while_a_still_refuses_save() {
    exercise_system_quit(Recovery::Save);
}

#[test]
fn explicit_discard_after_add_rollback_preserves_saved_draft_and_pending_send() {
    exercise_system_quit(Recovery::Discard);
}

fn exercise_system_quit(recovery: Recovery) {
    const BASELINE: &str = "A's saved baseline";
    let refuse_a = recovery != Recovery::Catalog;
    i_slint_backend_testing::init_no_event_loop();
    let ui = Postroom::new().unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let files = tempfile::tempdir().unwrap();
    let server_a = "http://127.0.0.1:8001";
    let server_b = "http://127.0.0.1:8002";
    let open = |server| LocalState::open_at(files.path(), server, "same-user").unwrap();
    let saved = |server: &str| SavedSession {
        server: server.into(),
        user_id: "same-user".into(),
        token: "synthetic-token".into(),
        login_session: false,
    };
    let (a_handle, b_handle) = (handle(1), handle(2));
    let catalog = ShutdownTestProfile::new(vec![
        (a_handle.clone(), saved(server_a)),
        (b_handle.clone(), saved(server_b)),
    ]);
    catalog.set_add_rollback_unavailable(true);

    let destination = Destination {
        room: "room".into(),
        root: None,
    };
    let last = Draft {
        edit: 2,
        text: "A's newest unsent text".into(),
    };
    let pending = PendingSend {
        pending_id: "a-uncertain-send".into(),
        channel_id: destination.room.clone(),
        root_id: None,
        body: "A's earlier submission".into(),
        file_ids: vec![],
    };
    let mut store = open(server_a);
    store.set_draft(&destination.room, None, BASELINE).unwrap();
    store.record_send(&pending).unwrap();
    let writer = DraftWriter::start(store, || {}).unwrap();
    let writable = Arc::new(AtomicBool::new(!refuse_a));
    let disk = writable.clone();
    let checks = Arc::new(AtomicUsize::new(0));
    let accepted = Arc::new(AtomicUsize::new(0));
    let (check_count, accepted_count) = (checks.clone(), accepted.clone());
    let (dispatch, foreground, task) = runtime.block_on(catalog.scope(async {
        assert_eq!(set_shared_active_if(&a_handle, None, 0), Some(true));
        let (_, catalog_rows) = crate::accounts::remembered_rows().unwrap();
        assert_eq!(catalog_rows.len(), 2);

        let mut dispatcher = dispatcher();
        let id = dispatcher
            .runtime
            .reserve(
                AccountKey::new(server_a, "same-user"),
                Some(a_handle.clone()),
            )
            .unwrap();
        let (commands, mut input) = mpsc::unbounded_channel();
        dispatcher.runtime.install(&id, commands).unwrap();
        let worker = tokio::spawn(async move {
            let mut last_revision = 0;
            let mut held = None;
            while let Some(command) = input.recv().await {
                match command {
                    WorkerCommand::Activate(_, _, reply) => reply.send(true).unwrap(),
                    WorkerCommand::Foreground(_, Command::Edit(_, key, draft)) => {
                        if draft.edit > last_revision {
                            last_revision = draft.edit;
                            held = Some((key, draft));
                            accepted_count.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    WorkerCommand::CheckDrafts(reply) => {
                        // Model an accepted edit held until the dispatcher drains A.
                        // A debounced write cannot make a missing drain pass.
                        check_count.fetch_add(1, Ordering::Relaxed);
                        if !disk.load(Ordering::Acquire) {
                            reply.send(false).unwrap();
                            continue;
                        }
                        if let Some((key, draft)) = held.take() {
                            assert!(writer.edit(key, draft));
                        }
                        reply.send(writer.fence()).unwrap();
                    }
                    WorkerCommand::Stop(mode, reply) => {
                        if mode == ExitMode::DiscardUnwritten {
                            assert!(recovery == Recovery::Discard);
                            assert!(held.is_some(), "the unwritten draft was already lost");
                            assert!(!disk.load(Ordering::Acquire));
                        } else {
                            assert!(held.is_none(), "stop did not drain A's pending edit");
                        }
                        let saved = writer.finish(mode);
                        reply.send(saved).unwrap();
                        return WorkerExit::Stopped(saved);
                    }
                    _ => panic!("quit must not resend an existing attempt"),
                }
            }
            panic!("the dispatcher dropped an unstopped draft writer");
        });
        dispatcher
            .tasks
            .push((id.clone(), WorkerTask::Running(worker)));
        dispatcher
            .handoff(&id, a_handle.clone(), SwitchTicket::default(), || {
                Ok(Some(()))
            })
            .await
            .unwrap();
        let foreground = dispatcher.foreground.clone().unwrap();

        // Start after cancelled Add has stopped B and left its exact rollback pending.
        let ticket = SwitchTicket::default();
        assert!(ticket.cancel());
        dispatcher.pending_add_rollbacks.push(AddRollback {
            handle: b_handle.clone(),
            source: a_handle.clone(),
            revision: 1,
            ticket,
        });
        let (input, requests) = mpsc::unbounded_channel();
        let (_events, publications) = mpsc::unbounded_channel();
        let dispatch = Handle {
            input,
            latest: Default::default(),
            route: dispatcher.route.clone(),
        };
        let task = crate::controller::spawn_with_test_catalog(dispatcher.run(
            requests,
            publications,
            |_, _, _| async { panic!("system save must not start a switch") },
        ));
        (dispatch, foreground, task)
    }));

    let state = Arc::new(Mutex::new(UiState {
        pending: HashMap::from([(destination.clone(), last.clone())]),
        draft_display: foreground.ports.draft_display.clone(),
        ..Default::default()
    }));
    let shutdown = shutdown::Shutdown::default();
    shutdown::wire_managed_exit(
        &shutdown,
        &ui,
        Some((&state, &foreground.activation, &foreground.ports)),
        &dispatch,
        runtime.handle(),
    );
    let finalized = Rc::new(Cell::new(0));
    let count = finalized.clone();
    shutdown.install(move |_, managed| {
        assert!(managed);
        count.set(count.get() + 1);
        Ok(())
    });

    // The managed shutdown entry point is called directly, outside the menu.
    shutdown.finish(&ui);
    assert!(matches!(shutdown.result(), Err(DrainError::Unconfirmed)));
    assert_eq!(finalized.get(), 0);
    assert!(dispatch.is_foreground(&foreground.activation));
    let drained_before_retry = checks.load(Ordering::Relaxed);
    let text_before_retry = open(server_a).try_draft(&destination.room, None).unwrap();
    runtime.block_on(catalog.scope(async {
        let (index, _) = crate::accounts::remembered_rows().unwrap();
        assert!(index.profiles.contains(&b_handle));
    }));
    assert_eq!(
        open(server_a).pending_sends().unwrap(),
        vec![pending.clone()]
    );

    catalog.set_add_rollback_unavailable(false);
    let scope = dispatch.exit_scope(Some(&foreground.activation)).unwrap();
    assert_eq!(
        runtime.block_on(dispatch.stop_scoped_outcome(scope, ExitMode::DiscardUnwritten)),
        StopOutcome::CatalogUnavailable,
        "an unavailable rollback must still be retried through Save",
    );
    if refuse_a {
        shutdown.finish(&ui);
        assert!(matches!(shutdown.result(), Err(DrainError::Unconfirmed)));
        assert_eq!(finalized.get(), 0);
        assert!(dispatch.is_foreground(&foreground.activation));
        assert_eq!(state.lock().unwrap().pending.get(&destination), Some(&last));
        assert_eq!(
            open(server_a).try_draft(&destination.room, None).unwrap(),
            BASELINE
        );
        assert_eq!(
            open(server_a).pending_sends().unwrap(),
            vec![pending.clone()]
        );
        runtime.block_on(catalog.scope(async {
            let (index, _) = crate::accounts::remembered_rows().unwrap();
            assert_eq!(index.active.as_ref(), Some(&a_handle));
            assert_eq!(index.profiles.as_slice(), std::slice::from_ref(&a_handle));
        }));
        assert_eq!(
            runtime.block_on(dispatch.stop_scoped_outcome(scope, ExitMode::Save)),
            StopOutcome::Failed,
            "a resolved catalogue failure must leave the draft failure visible",
        );
    }
    if recovery == Recovery::Discard {
        assert_eq!(
            runtime.block_on(dispatch.stop_scoped_outcome(scope, ExitMode::DiscardUnwritten)),
            StopOutcome::Stopped,
        );
        assert_eq!(finalized.get(), 0, "failed Save must never finalize");
    } else {
        writable.store(true, Ordering::Release);
        shutdown.finish_after_event_loop(&ui);
        shutdown.result().unwrap();
        shutdown.finish(&ui);
        assert_eq!(finalized.get(), 1);
    }
    assert!(runtime.block_on(async { timeout(WAIT, task).await.unwrap().unwrap().is_none() }));
    runtime.block_on(catalog.scope(async {
        let (index, _) = crate::accounts::remembered_rows().unwrap();
        assert_eq!(index.active.as_ref(), Some(&a_handle));
        assert_eq!(index.profiles, [a_handle]);
    }));
    assert_eq!(
        open(server_a).try_draft(&destination.room, None).unwrap(),
        if recovery == Recovery::Discard {
            BASELINE
        } else {
            last.text.as_str()
        },
    );
    assert_eq!(open(server_a).pending_sends().unwrap(), vec![pending]);
    assert_eq!(
        accepted.load(Ordering::Relaxed),
        1,
        "retry duplicated the draft revision"
    );
    assert!(
        drained_before_retry > 0,
        "catalog rollback failure skipped A's draft drain"
    );
    assert_eq!(
        text_before_retry,
        if refuse_a {
            BASELINE
        } else {
            last.text.as_str()
        }
    );
}
