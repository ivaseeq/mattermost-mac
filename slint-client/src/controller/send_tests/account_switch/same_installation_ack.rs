use super::*;

const B_USER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbb";
const B_TOKEN: &str = "same-installation-b-token";

fn assert_user(visit: &Foreground, user_id: &str) {
    let slot = visit.ports.slot.lock().unwrap();
    assert_eq!(slot.as_ref().unwrap().0.me().id, user_id);
}

#[tokio::test]
async fn same_installation_ack_preserves_other_users_pending_and_newer_draft() {
    timeout(WAIT * 4, async {
        let server = Server::start("same-installation-a-token").await;
        server.state.lock().unwrap().second_user = Some((B_TOKEN, B_USER, "fixture-b"));
        let a = session_handle(1, 1);
        let b = session_handle(2, 1);
        let profile = SharedProfile::new(vec![
            (a.clone(), credentials(&server)),
            (
                b.clone(),
                SavedSession {
                    user_id: B_USER.into(),
                    token: B_TOKEN.into(),
                    ..credentials(&server)
                },
            ),
        ]);
        profile
            .scope(async {
                let mut b_store = FakeCatalog
                    .open_local_state(&b, &server.origin, B_USER)
                    .unwrap()
                    .unwrap();
                b_store.set_draft(SAME_ROOM, None, B_DRAFT).unwrap();
                b_store
                    .record_send(&PendingSend {
                        pending_id: "same-installation-b-pending".into(),
                        channel_id: SAME_ROOM.into(),
                        root_id: None,
                        body: "B pending from an earlier attempt".into(),
                        file_ids: vec![],
                    })
                    .unwrap();
                let b_pending = b_store.pending_sends().unwrap();
                assert_eq!(b_pending.len(), 1);
                drop(b_store);

                let (dispatch, mut events, task) =
                    account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                        ForegroundPorts::default()
                    });
                let (a1, view) = visit(&dispatch, &mut events, None, &a, &server).await;
                assert_user(&a1, SAME_USER);
                let view = wait_for_confirmed_history(&mut events, &a1, view).await;
                let sent = edit(&view, ORIGINAL);
                let mut ack = server.hold_next_ack();
                assert!(dispatch.foreground(
                    &a1.activation,
                    Command::Send(view.epoch, room(), sent.clone(), vec![]),
                ));
                ack.arrived().await;
                let a_pending = store(&a, &server).pending_sends().unwrap();
                assert_eq!(a_pending.len(), 1);
                assert_ne!(a_pending[0].pending_id, b_pending[0].pending_id);
                {
                    let state = server.state.lock().unwrap();
                    assert_eq!(
                        state.posts[0]["pending_post_id"].as_str(),
                        Some(a_pending[0].pending_id.as_str())
                    );
                }

                assert!(dispatch.foreground(
                    &a1.activation,
                    Command::Edit(
                        view.epoch,
                        room(),
                        Draft {
                            edit: sent.edit + 1,
                            text: A_NEWER.into(),
                        },
                    ),
                ));
                let (b1, b_view) = visit(&dispatch, &mut events, Some(&a1), &b, &server).await;
                assert_user(&b1, B_USER);
                assert_ne!(a1.activation.worker_id(), b1.activation.worker_id());
                assert_eq!(b_view.draft.text, B_DRAFT);
                let (a2, returned) = visit(&dispatch, &mut events, Some(&b1), &a, &server).await;
                assert_user(&a2, SAME_USER);
                assert_ne!(a1.activation, a2.activation);
                assert_eq!(returned.draft.text, A_NEWER);
                assert_eq!(
                    returned.channel_delivery.attempt.as_str(),
                    a_pending[0].pending_id.as_str()
                );
                assert_eq!(store(&a, &server).pending_sends().unwrap(), a_pending);

                // History still omits the held post, so only its ACK can clear A's pending ID.
                ack.release();
                let acknowledged = snapshot(&mut events, &a2, |view| {
                    view.channel_delivery.attempt.is_empty()
                })
                .await;
                assert_eq!(acknowledged.draft.text, A_NEWER);
                let a_store = store(&a, &server);
                assert!(a_store.pending_sends().unwrap().is_empty());
                let b_store = FakeCatalog
                    .open_local_state(&b, &server.origin, B_USER)
                    .unwrap()
                    .unwrap();
                assert_drafts(&a_store, &b_store, &b_pending);

                let (b2, _) = visit(&dispatch, &mut events, Some(&a2), &b, &server).await;
                assert_user(&b2, B_USER);
                assert!(dispatch.stop(ExitMode::Save).await);
                assert!(task.await.unwrap().is_none());
                assert!(a_store.pending_sends().unwrap().is_empty());
                assert_drafts(&a_store, &b_store, &b_pending);
            })
            .await;
        server.finish_and_assert_posts(&[ORIGINAL]).await;
    })
    .await
    .expect("same-installation ACK regression timed out");
}

#[tokio::test]
async fn same_installation_sign_out_erases_only_a_with_pending_sends() {
    timeout(WAIT * 4, async {
        let server = Server::start("same-installation-sign-out-a-token").await;
        server.state.lock().unwrap().second_user = Some((B_TOKEN, B_USER, "fixture-b"));
        let a = session_handle(1, 1);
        let b = session_handle(2, 1);
        let profile = SharedProfile::new(vec![
            (a.clone(), credentials(&server)),
            (
                b.clone(),
                SavedSession {
                    user_id: B_USER.into(),
                    token: B_TOKEN.into(),
                    ..credentials(&server)
                },
            ),
        ]);
        profile
            .scope(async {
                let mut a_store = store(&a, &server);
                let mut b_store = FakeCatalog
                    .open_local_state(&b, &server.origin, B_USER)
                    .unwrap()
                    .unwrap();
                for (store, draft, pending_id) in [
                    (&mut a_store, ORIGINAL, "same-origin-sign-out-a"),
                    (&mut b_store, B_DRAFT, "same-origin-sign-out-b"),
                ] {
                    store.set_draft(SAME_ROOM, None, draft).unwrap();
                    store
                        .record_send(&PendingSend {
                            pending_id: pending_id.into(),
                            channel_id: SAME_ROOM.into(),
                            root_id: None,
                            body: format!("Earlier attempt {pending_id}"),
                            file_ids: vec![],
                        })
                        .unwrap();
                }
                let a_pending = a_store.pending_sends().unwrap();
                let b_pending = b_store.pending_sends().unwrap();
                assert_eq!(a_pending.len(), 1);
                assert_eq!(b_pending.len(), 1);
                assert_ne!(a_pending[0].pending_id, b_pending[0].pending_id);

                let (dispatch, mut events, task) =
                    account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                        ForegroundPorts::default()
                    });
                let (a1, view) = visit(&dispatch, &mut events, None, &a, &server).await;
                assert_user(&a1, SAME_USER);
                let view = wait_for_confirmed_history(&mut events, &a1, view).await;
                assert_eq!(view.draft.text, ORIGINAL);
                assert_eq!(
                    view.channel_delivery.attempt.as_str(),
                    a_pending[0].pending_id.as_str()
                );

                assert!(dispatch.foreground(&a1.activation, Command::SignOut(view.epoch)));
                loop {
                    if let Event::Foreground(None) = event(&mut events).await {
                        break;
                    }
                }
                assert!(!dispatch.is_foreground(&a1.activation));
                let index = FakeCatalog.index().unwrap();
                assert!(index.active.is_none());
                assert_eq!(index.profiles, [b.clone()]);
                assert!(
                    account_dispatch::verify_remembered(a.clone(), None, index.active_revision)
                        .await
                        .unwrap()
                        .is_none()
                );
                assert!(matches!(
                    a_store.try_draft(SAME_ROOM, None),
                    Err(local_state::Error::AccountErased)
                ));
                assert!(matches!(
                    a_store.pending_sends(),
                    Err(local_state::Error::AccountErased)
                ));

                let (b1, view) = visit(&dispatch, &mut events, None, &b, &server).await;
                assert_user(&b1, B_USER);
                let view = wait_for_confirmed_history(&mut events, &b1, view).await;
                assert_eq!(view.draft.text, B_DRAFT);
                assert_eq!(
                    view.channel_delivery.attempt.as_str(),
                    b_pending[0].pending_id.as_str()
                );
                assert!(dispatch.stop(ExitMode::Save).await);
                assert!(task.await.unwrap().is_none());

                let reopened = FakeCatalog
                    .open_local_state(&b, &server.origin, B_USER)
                    .unwrap()
                    .unwrap();
                assert_eq!(reopened.try_draft(SAME_ROOM, None).unwrap(), B_DRAFT);
                assert_eq!(reopened.pending_sends().unwrap(), b_pending);
            })
            .await;
        server.finish_and_assert_posts(&[]).await;
    })
    .await
    .expect("same-installation sign-out regression timed out");
}

#[tokio::test]
async fn same_installation_sign_out_preserves_b_background_writer_and_last_edit() {
    const B_LAST: &str = "B last edit before switching to A";

    timeout(WAIT * 4, async {
        let server = Server::start("same-installation-sign-out-writer-a-token").await;
        server.state.lock().unwrap().second_user = Some((B_TOKEN, B_USER, "fixture-b"));
        let a = session_handle(1, 1);
        let b = session_handle(2, 1);
        let profile = SharedProfile::new(vec![
            (a.clone(), credentials(&server)),
            (
                b.clone(),
                SavedSession {
                    user_id: B_USER.into(),
                    token: B_TOKEN.into(),
                    ..credentials(&server)
                },
            ),
        ]);
        profile
            .scope(async {
                let mut a_disk = store(&a, &server);
                a_disk.set_draft(SAME_ROOM, None, A_NEWER).unwrap();
                let mut b_disk = FakeCatalog
                    .open_local_state(&b, &server.origin, B_USER)
                    .unwrap()
                    .unwrap();
                b_disk.set_draft(SAME_ROOM, None, B_DRAFT).unwrap();

                let (dispatch, mut events, task) =
                    account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                        ForegroundPorts::default()
                    });
                let (b1, view) = visit(&dispatch, &mut events, None, &b, &server).await;
                assert_user(&b1, B_USER);
                let view = wait_for_confirmed_history(&mut events, &b1, view).await;
                assert_eq!(view.draft.text, B_DRAFT);
                let (pause, paused) = oneshot::channel();
                assert!(
                    b1.ports
                        .draft_check_pause
                        .lock()
                        .unwrap()
                        .replace(pause)
                        .is_none()
                );
                assert!(dispatch.check_drafts().await);
                let resume_writer = paused.await.unwrap();

                let last = edit(&view, B_LAST);
                assert!(dispatch.foreground(
                    &b1.activation,
                    Command::Edit(view.epoch, room(), last.clone())
                ));
                snapshot(&mut events, &b1, |view| {
                    view.draft.edit == last.edit && view.draft.text == last.text
                })
                .await;
                assert_eq!(b_disk.try_draft(SAME_ROOM, None).unwrap(), B_DRAFT);

                let (a1, view) = visit(&dispatch, &mut events, Some(&b1), &a, &server).await;
                assert_user(&a1, SAME_USER);
                let view = wait_for_confirmed_history(&mut events, &a1, view).await;
                assert_eq!(view.draft.text, A_NEWER);
                assert!(dispatch.foreground(&a1.activation, Command::SignOut(view.epoch)));
                loop {
                    if let Event::Foreground(None) = event(&mut events).await {
                        break;
                    }
                }
                assert_eq!(FakeCatalog.index().unwrap().profiles, [b.clone()]);
                assert!(matches!(
                    a_disk.try_draft(SAME_ROOM, None),
                    Err(local_state::Error::AccountErased)
                ));

                let (b2, returned) = visit(&dispatch, &mut events, None, &b, &server).await;
                assert_user(&b2, B_USER);
                assert_ne!(b2.activation, b1.activation);
                assert_eq!(b2.activation.worker_id(), b1.activation.worker_id());
                assert_eq!(returned.draft.edit, last.edit);
                assert_eq!(returned.draft.text, B_LAST);
                assert_eq!(b_disk.try_draft(SAME_ROOM, None).unwrap(), B_DRAFT);

                resume_writer.send(()).unwrap();
                assert!(dispatch.stop(ExitMode::Save).await);
                assert!(task.await.unwrap().is_none());
                let reopened = FakeCatalog
                    .open_local_state(&b, &server.origin, B_USER)
                    .unwrap()
                    .unwrap();
                assert_eq!(reopened.try_draft(SAME_ROOM, None).unwrap(), B_LAST);
            })
            .await;
        server.finish_and_assert_posts(&[]).await;
    })
    .await
    .expect("same-installation background writer sign-out regression timed out");
}
