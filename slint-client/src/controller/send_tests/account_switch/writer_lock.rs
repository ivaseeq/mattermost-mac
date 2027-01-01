use super::*;
use std::{io::ErrorKind, sync::mpsc as thread_channel, time::Instant};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switch_check_drafts_retries_contended_source_writer_before_ack() {
    timeout(WAIT * 6, async {
        let a = Server::start("writer-lock-a-token").await;
        let b = Server::start("writer-lock-b-token").await;
        let (a_handle, b_handle) = (session_handle(1, 1), session_handle(2, 1));
        let profile = SharedProfile::new(vec![
            (a_handle.clone(), credentials(&a)),
            (b_handle.clone(), credentials(&b)),
        ]);
        profile
            .scope(async {
                let mut disk_a = store(&a_handle, &a);
                let mut disk_b = store(&b_handle, &b);
                disk_b.set_draft(SAME_ROOM, None, B_DRAFT).unwrap();
                let (dispatch, mut events, task) =
                    account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                        ForegroundPorts::default()
                    });
                let (a1, view) = visit(&dispatch, &mut events, None, &a_handle, &a).await;
                let submitted = edit(&view, ORIGINAL);
                let mut ack = a.hold_next_ack();
                assert!(dispatch.foreground(
                    &a1.activation,
                    Command::Send(view.epoch, room(), submitted.clone(), vec![]),
                ));
                ack.arrived().await;
                a.assert_posts(&[ORIGINAL]);
                b.assert_posts(&[]);

                let (pause, paused) = oneshot::channel();
                assert!(
                    a1.ports
                        .draft_check_pause
                        .lock()
                        .unwrap()
                        .replace(pause)
                        .is_none()
                );
                assert!(dispatch.check_drafts().await);
                let resume_writer = paused.await.unwrap();
                let before = disk_a.try_draft(SAME_ROOM, None).unwrap();
                let outstanding = disk_a.pending_sends().unwrap();
                assert_eq!(outstanding.len(), 1);
                assert_eq!(outstanding[0].body, ORIGINAL);

                assert!(dispatch.foreground(
                    &a1.activation,
                    Command::Edit(
                        view.epoch,
                        room(),
                        Draft {
                            text: A_NEWER.into(),
                            edit: submitted.edit + 1,
                        }
                    ),
                ));
                let queued = snapshot(&mut events, &a1, |view| {
                    view.draft.text == A_NEWER && !view.channel_delivery.attempt.is_empty()
                })
                .await;
                assert_eq!(
                    queued.channel_delivery.attempt.as_str(),
                    outstanding[0].pending_id
                );
                let (b1, view_b) = visit(&dispatch, &mut events, Some(&a1), &b_handle, &b).await;
                assert_eq!(view_b.draft.text, B_DRAFT);
                assert_eq!(disk_a.try_draft(SAME_ROOM, None).unwrap(), before);

                // The permit callback runs with the profile-wide updates lock
                // held. Reject the control write after observing contention.
                let mut lock_owner = store(&b_handle, &b);
                let (locked, mut lock_held) = mpsc::unbounded_channel();
                let (release, unlock) = thread_channel::channel();
                let lock_task = tokio::task::spawn_blocking(move || {
                    let deadline = Instant::now() + WAIT;
                    loop {
                        assert!(
                            Instant::now() < deadline,
                            "fixture could not acquire the shared updates lock"
                        );
                        match lock_owner.try_set_draft_with_lock_status(
                            SAME_ROOM,
                            None,
                            "lock probe",
                            || {
                                locked.send(()).unwrap();
                                unlock.recv_timeout(WAIT).unwrap();
                                false
                            },
                        ) {
                            Ok(false) => break,
                            Ok(true) => panic!("fixture lock probe unexpectedly saved a draft"),
                            Err(local_state::Error::DraftLockBusy) => {
                                std::thread::sleep(Duration::from_millis(1));
                            }
                            Err(error) => panic!("fixture lock probe failed: {error:?}"),
                        }
                    }
                });
                lock_held
                    .recv()
                    .await
                    .expect("fixture did not acquire the lock");
                assert!(matches!(
                    disk_a.try_set_draft(SAME_ROOM, None, A_NEWER, || panic!("lock was bypassed")),
                    Err(local_state::Error::DraftIo(error)) if error.kind() == ErrorKind::WouldBlock
                ));
                resume_writer.send(()).unwrap();
                let contended = timeout(WAIT / 2, dispatch.check_drafts()).await;
                release.send(()).unwrap();
                lock_task.await.unwrap();
                assert!(!contended.expect("draft check waited for the lock to be released"));
                assert!(dispatch.is_foreground(&b1.activation));

                assert!(dispatch.check_drafts().await);
                assert_eq!(disk_a.try_draft(SAME_ROOM, None).unwrap(), A_NEWER);
                assert_eq!(disk_a.pending_sends().unwrap(), outstanding);
                assert_eq!(disk_b.try_draft(SAME_ROOM, None).unwrap(), B_DRAFT);
                assert!(disk_b.pending_sends().unwrap().is_empty());

                ack.release();
                let (a2, _) = visit(&dispatch, &mut events, Some(&b1), &a_handle, &a).await;
                let after_ack = snapshot(&mut events, &a2, |view| {
                    view.channel_delivery.attempt.is_empty()
                })
                .await;
                assert_eq!(after_ack.draft.text, A_NEWER);
                assert!(disk_a.pending_sends().unwrap().is_empty());
                assert!(dispatch.stop(ExitMode::Save).await);
                assert!(task.await.unwrap().is_none());
                assert_eq!(disk_a.try_draft(SAME_ROOM, None).unwrap(), A_NEWER);
                assert_eq!(disk_b.try_draft(SAME_ROOM, None).unwrap(), B_DRAFT);
            })
            .await;
        a.finish_and_assert_posts(&[ORIGINAL]).await;
        b.finish_and_assert_posts(&[]).await;
    })
    .await
    .expect("contended source writer scenario timed out");
}
