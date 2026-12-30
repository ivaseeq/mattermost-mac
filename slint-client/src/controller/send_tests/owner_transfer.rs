#[path = "resumed_pair.rs"]
pub(super) mod resumed_pair;

use super::*;

#[test]
fn quit_waits_for_handoff_when_the_window_drops_its_reply() {
    use crate::{Postroom, UiState, WorkspaceOwnership, account_dispatch, shutdown};
    use credentials::{FakeCatalog, SharedProfile};
    use runtime::ForegroundPorts;
    use session_binding::Catalog;
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
    };
    use tokio::sync::oneshot;

    i_slint_backend_testing::init_no_event_loop();
    let ui = Postroom::new().unwrap();
    // Keep the dispatcher and timers running while the UI drains via Handle::block_on.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let server = runtime.block_on(account_switch::Server::start("quit-handoff-token"));
    let handle = session_handle(1, 1);
    let profile = SharedProfile::new(vec![(
        handle.clone(),
        SavedSession {
            server: server.origin.clone(),
            user_id: account_switch::SAME_USER.into(),
            token: server.token.into(),
            login_session: false,
        },
    )]);
    let (ownership, commands, task, mut events, release_join, paused, last) = runtime
        .block_on(async {
            timeout(
                WAIT * 4,
                profile.scope(async {
                    assert!(FakeCatalog.set_active(&handle).unwrap());
                    let (commands, requests) = mpsc::unbounded_channel();
                    let (publish, mut views) = mpsc::unbounded_channel();
                    let (release_join, wait) = oneshot::channel();
                    let (detached, detached_ack) = oneshot::channel();
                    let ports = ForegroundPorts::default();
                    let legacy = spawn_with_test_catalog(async move {
                        let owner = run(
                            requests,
                            move |view| {
                                let _ = publish.send(view);
                            },
                            ports.slot,
                            ports.navigation,
                            ports.visibility,
                            ports.posting_visibility,
                            ports.draft_display,
                            mpsc::channel(1).0,
                        )
                        .await
                        .expect("handoff must return its original owner");
                        detached.send(owner.pause_drafts_for_test()).unwrap();
                        wait.await.unwrap();
                        Some(owner)
                    });
                    let ownership = WorkspaceOwnership::new(legacy);
                    assert!(commands.send(Command::Resume).is_ok());
                    let view = loop {
                        let view = views.recv().await.unwrap();
                        if view.selection.room.as_deref() == Some(account_switch::SAME_ROOM)
                            && !view.busy
                        {
                            break view;
                        }
                    };
                    let last = Draft {
                        edit: view.draft.edit + 1,
                        text: "last editor text before quitting during handoff".into(),
                    };
                    assert!(
                        commands
                            .send(Command::Edit(
                                view.epoch,
                                view.selection.destination(false).unwrap(),
                                last.clone(),
                            ))
                            .is_ok()
                    );
                    let (dispatch, events, task) = account_dispatch::spawn(
                        |_, _, _| async { panic!("handoff must reuse the authenticated worker") },
                        |_| ForegroundPorts::default(),
                    );
                    // Detaching the legacy owner can cancel its background HTTP
                    // work before the later Quit drain begins.
                    server.begin_worker_retirement();
                    let reply = ownership.transfer(
                        &tokio::runtime::Handle::current(),
                        commands.clone(),
                        dispatch,
                        view.epoch,
                    );
                    let paused = detached_ack.await.unwrap();
                    assert!(commands.is_closed());
                    drop(reply);
                    (
                        ownership,
                        commands,
                        task,
                        events,
                        release_join,
                        paused,
                        last,
                    )
                }),
            )
            .await
        })
        .expect("quit during ownership transfer setup timed out");

    let shutdown = shutdown::Shutdown::default();
    let state = Arc::new(Mutex::new(UiState {
        switching_account: true,
        ..Default::default()
    }));
    let _ = shutdown::ExitCheck::wire(
        &shutdown,
        &ui,
        state,
        commands.clone(),
        runtime.handle().clone(),
    );
    let attempts = Rc::new(Cell::new(0));
    let count = attempts.clone();
    let closing_owner = ownership.clone();
    let closing_commands = commands.clone();
    let (release_join, paused) = (RefCell::new(Some(release_join)), RefCell::new(Some(paused)));
    let runtime_handle = runtime.handle().clone();
    shutdown.prepare_finish(move || {
        count.set(count.get() + 1);
        let release_join = release_join.borrow_mut().take();
        let result = runtime_handle.block_on(async {
            let drain = closing_owner.prepare_shutdown(&closing_commands);
            tokio::pin!(drain);
            if let Some(release_join) = release_join {
                tokio::select! {
                    biased;
                    _ = &mut drain => panic!("quit returned before the legacy join was released"),
                    () = std::future::ready(()) => {}
                }
                release_join.send(()).unwrap();
            }
            timeout(WAIT, drain)
                .await
                .expect("owner shutdown timed out")
        });
        if let Some((resume, fence)) = paused.borrow_mut().take() {
            assert!(matches!(result, Err(shutdown::DrainError::Unconfirmed)));
            resume.send(()).unwrap();
            assert!(matches!(
                fence.recv_timeout(WAIT),
                Ok(crate::draft_io::DraftFence::Saved)
            ));
        }
        result
    });
    let runtime_handle = runtime.handle().clone();
    shutdown.install(move |_, managed| {
        assert!(!managed);
        assert!(matches!(
            runtime_handle.block_on(ownership.take_for_shutdown()),
            crate::WorkspaceOwner::Drained
        ));
        Ok(())
    });

    // The old queue is closed and the writer is held. During drain the new
    // foreground may cancel a background refresh before writing an HTTP byte.
    // There are no further required HTTP requests in this test.
    assert!(commands.is_closed());
    server.assert_posts(&[]);
    server.begin_quit_drain();
    // Close asks Slint to return, and no native Destroyed reaches this window.
    ui.invoke_request_quit();
    shutdown.finish_after_event_loop(&ui);
    shutdown.result().unwrap();
    assert_eq!(attempts.get(), 2);

    runtime.block_on(profile.scope(async {
        assert!(timeout(WAIT, task).await.unwrap().unwrap().is_none());
        let mut visits = 0;
        while let Some(event) = events.recv().await {
            if let account_dispatch::Event::Foreground(Some(visit)) = event {
                assert_eq!(visit.handle, handle);
                visits += 1;
            }
        }
        assert_eq!(visits, 1);
        let saved = FakeCatalog
            .open_local_state(&handle, &server.origin, account_switch::SAME_USER)
            .unwrap()
            .unwrap();
        assert_eq!(
            saved.try_draft(account_switch::SAME_ROOM, None).unwrap(),
            last.text
        );
    }));
    runtime.block_on(server.finish_and_assert_posts(&[]));
}

#[tokio::test]
async fn cancelled_transfer_after_legacy_queue_closes_keeps_the_last_edit() {
    use crate::{account_dispatch, draft_io::ExitMode};
    use credentials::{FakeCatalog, SharedProfile};
    use runtime::{ForegroundPorts, WorkerExit};
    use session_binding::Catalog;

    timeout(WAIT * 4, async {
        let server = account_switch::Server::start("cancel-transfer-token").await;
        let handle = session_handle(1, 1);
        let profile = SharedProfile::new(vec![(
            handle.clone(),
            local_state::SavedSession {
                server: server.origin.clone(),
                user_id: account_switch::SAME_USER.into(),
                token: server.token.into(),
                login_session: false,
            },
        )]);
        profile
            .scope(async {
                assert!(FakeCatalog.set_active(&handle).unwrap());
                let revision = FakeCatalog.index().unwrap().active_revision;
                let (commands, requests) = mpsc::unbounded_channel();
                let (publish, mut views) = mpsc::unbounded_channel();
                let ports = ForegroundPorts::default();
                let slot = ports.slot.clone();
                let mut legacy = spawn_with_test_catalog(run(
                    requests,
                    move |view| {
                        let _ = publish.send(view);
                    },
                    ports.slot,
                    ports.navigation,
                    ports.visibility,
                    ports.posting_visibility,
                    ports.draft_display,
                    mpsc::channel(1).0,
                ));
                assert!(commands.send(Command::Resume).is_ok());
                let view = loop {
                    let view = views.recv().await.unwrap();
                    if view.selection.room.as_deref() == Some(account_switch::SAME_ROOM)
                        && !view.busy
                    {
                        break view;
                    }
                };
                let last = Draft {
                    edit: view.draft.edit + 1,
                    text: "last edit before cancelling the handoff".into(),
                };
                assert!(
                    commands
                        .send(Command::Edit(
                            view.epoch,
                            view.selection.destination(false).unwrap(),
                            last.clone(),
                        ))
                        .is_ok()
                );

                let (dispatch, _events, dispatcher) = account_dispatch::spawn(
                    |_, _, _| async { panic!("a cancelled transfer must not start a second worker") },
                    |_| ForegroundPorts::default(),
                );
                let vacant = dispatch.exit_scope(None).unwrap();
                {
                    let transfer = crate::transfer_workspace_owner(
                        &commands, &mut legacy, &dispatch, view.epoch,
                    );
                    // Stop polling the receiver as soon as the legacy loop closes its queue,
                    // even if its transfer reply has also become ready.
                    tokio::select! {
                        biased;
                        _ = commands.closed() => {}
                        _ = transfer => panic!("the transfer advanced past the cancellation boundary"),
                    }
                }

                let owner = legacy.await.unwrap().expect("legacy join must retain the owner");
                assert_eq!(owner.identity.handle, handle);
                assert!(owner.selection_is_current());
                assert!(slot.lock().unwrap().is_none());
                assert!(dispatch.exit_scope(None) == Some(vacant));
                assert!(dispatch.reserve_owner(owner.identity.clone()).await.is_none());
                assert!(!dispatch.stop(ExitMode::Save).await);

                server.begin_quit_drain();
                assert!(matches!(owner.worker.finish(ExitMode::Save).await, WorkerExit::Stopped(true)));
                let saved = FakeCatalog
                    .open_local_state(&handle, &server.origin, account_switch::SAME_USER)
                    .unwrap()
                    .unwrap();
                assert_eq!(saved.try_draft(account_switch::SAME_ROOM, None).unwrap(), last.text);
                assert_eq!(FakeCatalog.index().unwrap().active_revision, revision);
                drop(dispatch);
                assert!(dispatcher.await.unwrap().is_some());
            })
            .await;
        server.finish_and_assert_posts(&[]).await;
    })
    .await
    .expect("cancelled ownership transfer regression timed out");
}

#[tokio::test]
async fn session_only_transfer_keeps_the_legacy_route_and_writer() {
    use crate::{OwnerTransfer, OwnerTransferError, account_dispatch};
    use runtime::ForegroundPorts;

    timeout(WAIT * 4, async {
        let server = account_switch::Server::start("session-only-transfer-token").await;
        let profile = tempfile::tempdir().unwrap();
        let ports = ForegroundPorts::default();
        let slot = ports.slot.clone();
        let (commands, requests) = mpsc::unbounded_channel();
        let (publish, mut views) = mpsc::unbounded_channel();
        let mut legacy = tokio::spawn(credentials::PROFILE.scope(
            profile.path().to_owned(),
            run(
                requests,
                move |view| {
                    let _ = publish.send(view);
                },
                ports.slot,
                ports.navigation,
                ports.visibility,
                ports.posting_visibility,
                ports.draft_display,
                mpsc::channel(1).0,
            ),
        ));
        assert!(
            commands
                .send(Command::Login {
                    server: server.origin.clone(),
                    login: "fixture".into(),
                    secret: "synthetic-password".into(),
                })
                .is_ok()
        );
        let view = loop {
            let view = views.recv().await.unwrap();
            if view.signed_in && view.selection.room.as_deref() == Some(account_switch::SAME_ROOM) {
                break view;
            }
        };
        let (dispatch, _events, dispatcher) = account_dispatch::spawn(
            |_, _, _| async { panic!("a session-only owner must keep its original worker") },
            |_| ForegroundPorts::default(),
        );
        let vacant = dispatch.exit_scope(None).unwrap();
        assert!(matches!(
            crate::transfer_workspace_owner(&commands, &mut legacy, &dispatch, view.epoch + 1)
                .await,
            Err(OwnerTransferError::SourceRetained)
        ));
        assert!(matches!(
            crate::transfer_workspace_owner(&commands, &mut legacy, &dispatch, view.epoch).await,
            Ok(OwnerTransfer::SessionOnly)
        ));
        assert!(dispatch.exit_scope(None) == Some(vacant));
        let (client, epoch) = slot.lock().unwrap().clone().unwrap();
        assert_eq!(epoch, view.epoch);
        assert_eq!(client.server(), server.origin);
        let draft = Draft {
            text: "session-only input after transfer check".into(),
            edit: view.draft.edit + 1,
        };
        assert!(
            commands
                .send(Command::Edit(
                    epoch,
                    view.selection.destination(false).unwrap(),
                    draft.clone(),
                ))
                .is_ok()
        );
        server.begin_quit_drain();
        assert!(
            commands
                .send(Command::Shutdown(crate::draft_io::ExitMode::Save))
                .is_ok()
        );
        assert!(legacy.await.unwrap().is_none());
        let saved = LocalState::open_at(profile.path(), client.server(), account_switch::SAME_USER)
            .unwrap();
        assert_eq!(
            saved.try_draft(account_switch::SAME_ROOM, None).unwrap(),
            draft.text
        );
        assert!(dispatch.stop(crate::draft_io::ExitMode::Save).await);
        assert!(dispatcher.await.unwrap().is_none());
        server.finish_and_assert_posts(&[]).await;
    })
    .await
    .expect("session-only ownership regression timed out");
}
