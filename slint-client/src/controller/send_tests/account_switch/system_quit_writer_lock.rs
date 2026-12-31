use super::*;
use crate::{
    Postroom, UiState,
    shutdown::{self, DrainError},
};
use std::{
    cell::Cell,
    collections::HashMap,
    rc::Rc,
    sync::{Mutex, mpsc as thread_channel},
};

#[test]
fn system_quit_retries_b_after_a_releases_the_shared_updates_lock() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = Postroom::new().unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (a_handle, b_handle) = (session_handle(1, 1), session_handle(2, 1));
    let (a, b) = runtime.block_on(async {
        (
            Server::start("system-lock-a-token").await,
            Server::start("system-lock-b-token").await,
        )
    });
    let profile = SharedProfile::new(vec![
        (a_handle.clone(), credentials(&a)),
        (b_handle.clone(), credentials(&b)),
    ]);
    let (dispatch, task, b1, view, resume_b, mut disk_a, mut disk_b) =
        runtime.block_on(profile.scope(async {
            let mut disk_a = store(&a_handle, &a);
            let mut disk_b = store(&b_handle, &b);
            disk_a.set_draft(SAME_ROOM, None, A_NEWER).unwrap();
            disk_b
                .set_draft(SAME_ROOM, None, "previous B draft")
                .unwrap();
            let (dispatch, mut events, task) =
                account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                    ForegroundPorts::default()
                });
            let (a1, view) = visit(&dispatch, &mut events, None, &a_handle, &a).await;
            assert_eq!(view.draft.text, A_NEWER);
            let (b1, view) = visit(&dispatch, &mut events, Some(&a1), &b_handle, &b).await;
            let (pause, paused) = oneshot::channel();
            assert!(
                b1.ports
                    .draft_check_pause
                    .lock()
                    .unwrap()
                    .replace(pause)
                    .is_none()
            );
            assert!(timeout(WAIT, dispatch.check_drafts()).await.unwrap());
            let resume_b = timeout(WAIT, paused).await.unwrap().unwrap();
            assert!(dispatch.foreground(
                &b1.activation,
                Command::Edit(view.epoch, room(), edit(&view, B_DRAFT)),
            ));
            let view = snapshot(&mut events, &b1, |view| view.draft.text == B_DRAFT).await;
            (dispatch, task, b1, view, resume_b, disk_a, disk_b)
        }));

    let display = b1.ports.draft_display.clone();
    assert!(display.render(&view, &HashMap::new()));
    let state = Arc::new(Mutex::new(UiState {
        view,
        draft_display: display,
        ..Default::default()
    }));
    let shutdown = shutdown::Shutdown::default();
    shutdown::wire_managed_exit(
        &shutdown,
        &ui,
        Some((&state, &b1.activation, &b1.ports)),
        &dispatch,
        runtime.handle(),
    );
    let finished = Rc::new(Cell::new(false));
    let finish = finished.clone();
    shutdown.install(move |_, managed| {
        assert!(managed);
        assert!(!finish.replace(true));
        Ok(())
    });

    assert_eq!(
        disk_b.try_draft(SAME_ROOM, None).unwrap(),
        "previous B draft"
    );
    let (locked, lock_held) = oneshot::channel();
    let (release_a, unlock) = thread_channel::channel();
    let lock_task = runtime.spawn_blocking(move || {
        assert!(
            !disk_a
                .try_set_draft(SAME_ROOM, None, "lock probe", || {
                    locked.send(()).unwrap();
                    unlock.recv_timeout(WAIT).unwrap();
                    false
                })
                .unwrap()
        );
    });
    runtime.block_on(async { timeout(WAIT, lock_held).await.unwrap().unwrap() });
    assert!(matches!(
        disk_b.try_set_draft_with_lock_status(SAME_ROOM, None, "lock probe", || false),
        Err(local_state::Error::DraftLockBusy)
    ));
    resume_b.send(()).unwrap();

    // Destroyed reaches the shared writer lock while B's accepted edit is queued.
    shutdown.finish(&ui);
    assert!(matches!(shutdown.result(), Err(DrainError::Unconfirmed)));
    assert!(!finished.get());
    assert!(dispatch.is_foreground(&b1.activation));
    release_a.send(()).unwrap();
    runtime.block_on(async { lock_task.await.unwrap() });

    shutdown.finish_after_event_loop(&ui);
    shutdown.result().unwrap();
    assert!(finished.get());
    runtime.block_on(profile.scope(async {
        assert!(timeout(WAIT, task).await.unwrap().unwrap().is_none());
        assert_eq!(
            store(&a_handle, &a).try_draft(SAME_ROOM, None).unwrap(),
            A_NEWER
        );
        assert_eq!(
            store(&b_handle, &b).try_draft(SAME_ROOM, None).unwrap(),
            B_DRAFT
        );
    }));
    runtime.block_on(async {
        a.finish_and_assert_posts(&[]).await;
        b.finish_and_assert_posts(&[]).await;
    });
}
