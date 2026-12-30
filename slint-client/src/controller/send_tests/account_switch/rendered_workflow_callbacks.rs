use super::{
    A_NEWER, Accounts, B_DRAFT, Catalog, Event, ExitMode, FakeCatalog, ForegroundPorts,
    ManagedAccounts, ManagedWorkspace, ORIGINAL, Postroom, SAME_ROOM, Server, SharedProfile, WAIT,
    account_dispatch, apply_managed_event, credentials, frame, session_handle, shutdown, store,
    visit, wire_managed_switch,
};
use futures_util::FutureExt;
use i_slint_backend_testing::init_integration_test_with_mock_time;
use slint::{ComponentHandle, Model};
use std::{
    cell::RefCell,
    panic::{AssertUnwindSafe, resume_unwind},
    rc::Rc,
    time::Duration,
};
use tokio::time::timeout;

#[test]
fn slint_account_callbacks_preserve_drafts_across_a_b_a_and_late_ack() {
    init_integration_test_with_mock_time();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    let handle = runtime.handle().clone();
    let result = Rc::new(RefCell::new(None));
    let completion = result.clone();
    slint::spawn_local(async move {
        let outcome = AssertUnwindSafe(timeout(WAIT * 8, exercise(&handle)))
            .catch_unwind()
            .await;
        completion.replace(Some(outcome));
        slint::quit_event_loop().unwrap();
    })
    .unwrap();
    slint::run_event_loop_until_quit().unwrap();
    match result
        .borrow_mut()
        .take()
        .expect("Slint stopped before the workflow completed")
    {
        Ok(result) => result.expect("account callback workflow timed out"),
        Err(panic) => resume_unwind(panic),
    }
}

async fn exercise(runtime: &tokio::runtime::Handle) {
    let a = Server::start_named("callback-switch-a-token", "alpha").await;
    let b = Server::start_named("callback-switch-b-token", "beta").await;
    let (a_handle, b_handle) = (session_handle(1, 1), session_handle(2, 1));
    let profile = SharedProfile::new(vec![
        (a_handle.clone(), credentials(&a)),
        (b_handle.clone(), credentials(&b)),
    ]);

    profile
        .scope(async {
            let (dispatch, mut events, task) =
                account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                    ForegroundPorts::default()
                });
            let (a1, view) = visit(&dispatch, &mut events, None, &a_handle, &a).await;
            let ui = Postroom::new().unwrap();
            ui.show().unwrap();
            let list = Rc::new(ManagedAccounts::default());
            let workspace = Rc::new(RefCell::new(None::<ManagedWorkspace>));
            let shutdown = shutdown::Shutdown::default();
            #[cfg(target_os = "macos")]
            let file_drop = crate::media::FileDrop::new(
                &ui,
                &crate::Ui::default(),
                &tokio::sync::mpsc::unbounded_channel().0,
                &a1.ports.navigation,
            );
            wire_managed_switch(&ui, dispatch.clone(), workspace.clone(), list.clone());
            let render = |event| {
                if let Event::Failed(error) = &event {
                    panic!("dispatcher workflow failed: {error}");
                }
                apply_managed_event(
                    &ui,
                    runtime,
                    &dispatch,
                    &mut workspace.borrow_mut(),
                    &shutdown,
                    &list,
                    event,
                    #[cfg(target_os = "macos")]
                    &file_drop,
                );
            };
            render(Event::Foreground(Some(a1.clone())));
            render(Event::Snapshot(a1.activation.clone(), view));

            let mut pump = async |reason: &str, ready: &dyn Fn() -> bool| {
                timeout(WAIT, async {
                    loop {
                        while let Ok(event) = events.try_recv() {
                            render(event);
                        }
                        frame();
                        if ready() {
                            return;
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("waiting for {reason}"));
            };
            let ready = |server: &Server| {
                ui.get_signed_in()
                    && !ui.get_busy()
                    && !ui.global::<Accounts>().get_busy()
                    && ui.get_server_address().as_str() == server.origin
                    && ui.get_selected_room().as_str() == SAME_ROOM
            };
            let switch = |server: &Server| {
                let accounts = ui.global::<Accounts>();
                assert!(!accounts.get_busy());
                let row = accounts
                    .get_rows()
                    .iter()
                    .find(|row| row.server.as_str() == server.origin)
                    .expect("missing verified switch row");
                assert!(!row.active && row.remembered && row.state == "online");
                assert!(!row.key.is_empty());
                accounts.invoke_switch_account(row.key);
            };

            pump("A's verified account rows", &|| ready(&a)).await;
            let mut ack = a.hold_next_ack();
            ui.invoke_change_draft(ORIGINAL.into(), false);
            ui.invoke_send_post(ORIGINAL.into());
            ack.arrived().await;
            a.assert_posts(&[ORIGINAL]);
            b.assert_posts(&[]);
            pump("A's submitted delivery", &|| {
                !ui.get_channel_delivery().attempt.is_empty()
            })
            .await;
            let attempt = ui.get_channel_delivery().attempt;

            ui.invoke_change_draft(A_NEWER.into(), false);
            switch(&b);
            pump("B's editor", &|| ready(&b)).await;
            assert_eq!(
                FakeCatalog.index().unwrap().active.as_ref(),
                Some(&b_handle)
            );
            assert!(ui.get_draft().is_empty());
            assert!(ui.get_channel_delivery().attempt.is_empty());
            ui.invoke_change_draft(B_DRAFT.into(), false);

            switch(&a);
            pump("A's returned editor", &|| ready(&a)).await;
            let a2 = workspace
                .borrow()
                .as_ref()
                .unwrap()
                .foreground
                .activation
                .clone();
            assert_eq!(a2.worker_id(), a1.activation.worker_id());
            assert_ne!(a2, a1.activation);
            assert_eq!(
                FakeCatalog.index().unwrap().active.as_ref(),
                Some(&a_handle)
            );
            assert_eq!(ui.get_draft().as_str(), A_NEWER);
            assert_eq!(ui.get_channel_delivery().attempt, attempt);

            ack.release();
            pump("A's applied ACK", &|| {
                ready(&a) && ui.get_channel_delivery().attempt.is_empty()
            })
            .await;
            assert_eq!(ui.get_draft().as_str(), A_NEWER);
            assert!(store(&a_handle, &a).pending_sends().unwrap().is_empty());
            a.reveal_acked_post();

            switch(&b);
            pump("B's editor after the ACK", &|| ready(&b)).await;
            assert_eq!(ui.get_draft().as_str(), B_DRAFT);
            assert!(ui.get_channel_delivery().attempt.is_empty());
            assert!(dispatch.stop(ExitMode::Save).await);
            assert!(task.await.unwrap().is_none());
            assert_eq!(
                store(&a_handle, &a).try_draft(SAME_ROOM, None).unwrap(),
                A_NEWER
            );
            assert_eq!(
                store(&b_handle, &b).try_draft(SAME_ROOM, None).unwrap(),
                B_DRAFT
            );
            assert!(store(&b_handle, &b).pending_sends().unwrap().is_empty());
            ui.hide().unwrap();
        })
        .await;

    a.finish_and_assert_posts(&[ORIGINAL]).await;
    b.finish_and_assert_posts(&[]).await;
}
