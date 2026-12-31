use super::*;
use std::sync::atomic::AtomicBool;

#[tokio::test]
async fn ended_worker_and_add_cleanup_keep_independent_reservations() {
    timeout(WAIT, async {
        for saved in [false, true] {
            let mut dispatcher = dispatcher();
            let (events, mut output) = mpsc::unbounded_channel();
            dispatcher.events = events;
            let key = AccountKey::new("http://127.0.0.1:8002", "same-user");
            let id = dispatcher
                .runtime
                .reserve(key.clone(), Some(handle(2)))
                .unwrap();
            let other = dispatcher
                .runtime
                .reserve(
                    AccountKey::new("http://127.0.0.1:8003", "same-user"),
                    Some(handle(3)),
                )
                .unwrap();
            let (commands, mut input) = mpsc::unbounded_channel();
            dispatcher.runtime.install(&id, commands).unwrap();
            let task = tokio::spawn(async move {
                let Some(WorkerCommand::Stop(ExitMode::Save, reply)) = input.recv().await else {
                    panic!("expected a draft save");
                };
                reply.send(false).unwrap();
                let Some(WorkerCommand::Stop(ExitMode::Save, reply)) = input.recv().await else {
                    panic!("expected a retry for the same writer");
                };
                reply.send(saved).unwrap();
                WorkerExit::Stopped(saved)
            });
            dispatcher
                .tasks
                .push((id.clone(), WorkerTask::Running(task)));
            dispatcher
                .ended_with_drafts
                .extend([id.clone(), other.clone()]);
            for (owner, target) in [(&id, 2), (&other, 3)] {
                let ticket = SwitchTicket::default();
                assert!(ticket.cancel());
                dispatcher.add_rollbacks.push((
                    owner.clone(),
                    AddRollback {
                        handle: handle(target),
                        source: handle(1),
                        revision: 1,
                        ticket,
                    },
                ));
            }

            assert!(!dispatcher.stop_worker(&id, ExitMode::Save).await);
            assert_eq!(dispatcher.ended_with_drafts.len(), 2);
            assert_eq!(dispatcher.add_rollbacks.len(), 2);
            assert_eq!(
                dispatcher.runtime.reserve(key.clone(), None),
                Err(id.clone())
            );
            assert!(output.try_recv().is_err());

            // Separate a running refusal from the joined terminal result,
            // regardless of when the task reports completion to the dispatcher.
            let stopped = dispatcher.stop_worker(&id, ExitMode::Save).await;
            if !stopped && !dispatcher.tasks.is_empty() {
                assert!(!dispatcher.stop_worker(&id, ExitMode::Save).await);
            }
            assert!(dispatcher.tasks.is_empty());
            assert_eq!(dispatcher.ended_with_drafts, [other.clone()]);
            assert_eq!(dispatcher.add_rollbacks.len(), 1);
            assert_eq!(dispatcher.add_rollbacks[0].0, other);
            let replacement = dispatcher
                .runtime
                .reserve(key, Some(generation(2, 2)))
                .unwrap();
            assert_ne!(replacement, id);
            let Event::Failed(error) = output.try_recv().unwrap() else {
                panic!("missing cleanup outcome")
            };
            if saved {
                // This fixture has no catalogue; the error proves the exact rollback was attempted.
                assert_eq!(
                    error,
                    local_state::Error::CredentialStoreAccessFailed.to_string()
                );
            } else {
                assert!(error.ends_with("Its sign-in was kept."));
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn ended_account_retries_save_before_reusing_its_reservation() {
    timeout(WAIT, async {
        let mut dispatcher = dispatcher();
        let key_a = AccountKey::new("https://a.fixture.invalid", "same-user");
        let key_b = AccountKey::new("https://b.fixture.invalid", "same-user");
        let other_user = AccountKey::new("https://a.fixture.invalid", "another-user");
        let old = dispatcher
            .runtime
            .reserve(key_a.clone(), Some(handle(1)))
            .unwrap();
        let (commands, mut input) = mpsc::unbounded_channel();
        dispatcher.runtime.install(&old, commands).unwrap();
        let writable = Arc::new(AtomicBool::new(false));
        let attempts = Arc::new(AtomicUsize::new(0));
        let (disk, stops) = (writable.clone(), attempts.clone());
        let profile = tempfile::tempdir().unwrap();
        let draft_path = profile.path().join("a-draft");
        let stored = draft_path.clone();
        let worker = tokio::spawn(async move {
            while let Some(command) = input.recv().await {
                let WorkerCommand::Stop(ExitMode::Save, reply) = command else {
                    panic!("ended worker may only retry save");
                };
                stops.fetch_add(1, Ordering::SeqCst);
                if disk.load(Ordering::SeqCst) {
                    std::fs::write(stored, "latest A draft").unwrap();
                    let _ = reply.send(true);
                    return WorkerExit::Stopped(true);
                }
                let _ = reply.send(false);
            }
            panic!("ended worker abandoned its draft");
        });
        dispatcher
            .tasks
            .push((old.clone(), WorkerTask::Running(worker)));

        dispatcher.retire_ended_worker(&old).await;
        assert!(dispatcher.ended_with_drafts.contains(&old));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        let ticket = SwitchTicket::default();
        let cancelled = SwitchTicket::default();
        assert!(cancelled.cancel());
        assert!(
            dispatcher
                .reserve_manual_worker(&key_a, &cancelled)
                .await
                .unwrap()
                .is_none()
        );
        let other = dispatcher
            .reserve_manual_worker(&key_b, &ticket)
            .await
            .unwrap()
            .unwrap();
        let other_user_worker = dispatcher
            .reserve_manual_worker(&other_user, &ticket)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert!(!draft_path.exists());
        assert!(
            dispatcher
                .reserve_manual_worker(&key_a, &ticket)
                .await
                .is_err()
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert_eq!(
            dispatcher
                .runtime
                .reserve(key_a.clone(), Some(generation(1, 2))),
            Err(old.clone())
        );

        writable.store(true, Ordering::SeqCst);
        let renewed = dispatcher
            .reserve_manual_worker(&key_a, &ticket)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(renewed, old);
        assert!(dispatcher.tasks.is_empty());
        assert!(dispatcher.ended_with_drafts.is_empty());
        assert_eq!(
            std::fs::read_to_string(draft_path).unwrap(),
            "latest A draft"
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        dispatcher.retire_ended_worker(&old).await;
        assert_eq!(dispatcher.runtime.reserve(key_a, None), Err(renewed));
        assert_eq!(dispatcher.runtime.reserve(key_b, None), Err(other));
        assert_eq!(
            dispatcher.runtime.reserve(other_user, None),
            Err(other_user_worker)
        );
    })
    .await
    .unwrap();
}

/// Exercise the dispatcher from the point where it holds the joined old owner.
pub(crate) async fn retry_selected_retained_owner(
    held: Box<runtime::HeldWorker>,
    old_handle: SessionHandle,
    candidate: VerifiedSwitch,
    manual_client: mm_client::Client,
    recovered: Option<&SessionHandle>,
    ticket: SwitchTicket,
    retry: (
        impl FnOnce() -> u64,
        Option<impl Future<Output = (Option<SessionHandle>, u64, mm_client::Client)>>,
    ),
) -> Box<runtime::HeldWorker> {
    let mut dispatcher = dispatcher();
    let (server, user) = candidate.account.identity();
    let key = AccountKey::new(server, user);
    let old = dispatcher
        .runtime
        .reserve(key.clone(), Some(old_handle.clone()))
        .unwrap();
    dispatcher.tasks.push((old.clone(), WorkerTask::Held(held)));
    dispatcher.ended_with_drafts.push(old.clone());

    let target = candidate.target.clone();
    assert!(
        dispatcher
            .select_retained_worker(
                key.clone(),
                old.clone(),
                0,
                candidate,
                SwitchTicket::default()
            )
            .await
            .unwrap()
            .is_none()
    );
    assert!(dispatcher.foreground.is_none());
    assert_eq!(
        dispatcher.runtime.reserve(key.clone(), None),
        Err(old.clone())
    );
    let scope = dispatcher.route.lock().unwrap().scope(None).unwrap();
    let (selected_revision, retry_after_cancel) = retry;
    let revision = selected_revision();
    assert!(
        dispatcher
            .manual_sign_in(ManualSelection {
                scope,
                expected: Some(old_handle),
                revision,
                client: manual_client.clone(),
                ticket: SwitchTicket::default(),
            })
            .await
            .is_err()
    );
    assert!(
        dispatcher
            .manual_sign_in(ManualSelection {
                scope,
                expected: Some(target.clone()),
                revision: revision - 1,
                client: manual_client.clone(),
                ticket: SwitchTicket::default(),
            })
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        dispatcher.runtime.reserve(key.clone(), None),
        Err(old.clone())
    );
    let result = dispatcher
        .manual_sign_in(ManualSelection {
            scope,
            expected: Some(target.clone()),
            revision,
            client: manual_client,
            ticket,
        })
        .await;
    let retried = retry_after_cancel.is_some();
    let result = if let Some(retry_after_cancel) = retry_after_cancel {
        assert!(matches!(result, Ok(None)));
        assert!(dispatcher.foreground.is_none());
        assert_eq!(
            dispatcher.runtime.reserve(key.clone(), None),
            Err(old.clone())
        );
        assert!(matches!(
            dispatcher.tasks.as_slice(),
            [(_, WorkerTask::Held(_))]
        ));
        let (selected, revision, client) = retry_after_cancel.await;
        dispatcher
            .manual_sign_in(ManualSelection {
                scope,
                expected: selected,
                revision,
                client,
                ticket: SwitchTicket::default(),
            })
            .await
    } else {
        result
    };
    let Some(recovered) = recovered else {
        if retried {
            assert!(
                matches!(result, Err(error) if error == "A controller still owns this account’s drafts.")
            );
        } else {
            assert!(matches!(result, Ok(None)));
        }
        assert!(dispatcher.foreground.is_none());
        assert_eq!(dispatcher.runtime.reserve(key, None), Err(old.clone()));
        assert_eq!(dispatcher.tasks.len(), 1);
        let (owner, WorkerTask::Held(held)) = dispatcher.tasks.pop().unwrap() else {
            panic!("the original owner must keep the retained input");
        };
        assert_eq!(owner, old);
        return held;
    };
    let activation = match result {
        Ok(Some(ManualSignIn::Remembered(activation))) => activation,
        Err(error) => panic!("retry must activate the confirmed generation: {error}"),
        _ => panic!("retry must activate the confirmed generation"),
    };
    let active = activation.worker_id().clone();
    assert_ne!(active, old);
    assert_eq!(&dispatcher.foreground.as_ref().unwrap().handle, recovered);
    assert_eq!(dispatcher.runtime.reserve(key, None), Err(active.clone()));
    assert!(dispatcher.ended_with_drafts.is_empty());
    assert!(dispatcher.deactivate(&activation).await);
    dispatcher.clear_foreground();
    assert_eq!(dispatcher.tasks.len(), 1);
    let (owner, WorkerTask::Running(task)) = dispatcher.tasks.pop().unwrap() else {
        panic!("only the new owner must be running");
    };
    assert_eq!(owner, active);
    drop(dispatcher);
    let WorkerExit::DraftsHeld(held) = task.await.unwrap() else {
        panic!("expected the retained text from the sole owner");
    };
    held
}
