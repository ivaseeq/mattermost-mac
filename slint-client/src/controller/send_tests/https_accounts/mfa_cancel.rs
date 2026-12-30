use super::*;
use crate::{Accounts, ManagedAccounts, ManagedWorkspace, Postroom, login_form, wire_managed_add};
use i_slint_backend_testing::{init_integration_test_with_mock_time, mock_elapsed_time};
use slint::ComponentHandle;
use std::{
    cell::RefCell,
    rc::Rc,
    sync::{Mutex, atomic::Ordering, mpsc as sync_channel},
    time::Duration,
};
use tokio::sync::oneshot;

#[test]
#[ignore = "regression for an accepted edit lost when Add is cancelled during MFA"]
fn https_mfa_cancel_persists_an_edit_accepted_before_add() {
    let Some(trust) = std::env::var_os("POSTROOM_TEST_TLS_TRUST") else {
        run_https_fixture("mfa-cancel");
        return;
    };
    assert_eq!(trust.to_str(), Some("trusted"));
    let server = std::env::var("POSTROOM_TEST_HTTPS_INSTALLATION").unwrap();
    let installation = Client::browser_workspace(&server).unwrap();
    assert_eq!(installation.as_str(), server);
    assert_eq!(installation.scheme(), "https");
    assert_eq!(installation.host_str(), Some("127.0.0.1"));
    assert!(installation.port().is_some_and(|port| port >= 1024));
    assert_eq!(installation.path(), "/mattermost");

    init_integration_test_with_mock_time();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    let handle = runtime.handle().clone();
    slint::spawn_local(async move {
        let result = timeout(WAIT * 5, exercise(&handle, &server)).await;
        slint::quit_event_loop().unwrap();
        result.expect("HTTPS MFA Cancel did not complete");
    })
    .unwrap();
    slint::run_event_loop_until_quit().unwrap();
}

async fn exercise(runtime: &tokio::runtime::Handle, server: &str) {
    const EDIT: &str = "Already accepted before opening Add";
    let handle = session_handle(1, 1);
    let profile = SharedProfile::new(vec![(
        handle.clone(),
        SavedSession {
            server: server.into(),
            user_id: "a".into(),
            token: "fixture-a".into(),
            login_session: false,
        },
    )]);
    profile
        .scope(async {
            let a = Client::resume_saved(server, "fixture-a", "a", false)
                .await
                .unwrap();
            let store = FakeCatalog
                .open_local_state(&handle, server, "a")
                .unwrap()
                .unwrap();
            let (dispatch, mut events, task) =
                account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                    ForegroundPorts::default()
                });
            let (active, view) = visit(&dispatch, &mut events, None, &handle, &a).await;
            let selection = view.selection.clone();
            let ui = Postroom::new().unwrap();
            ui.show().unwrap();
            let accounts = Rc::new(ManagedAccounts::default());

            // Keep the real UI command receiver unpolled until Add is open.
            let (drained, ready) = oneshot::channel();
            let drained = Mutex::new(Some(drained));
            let relay = tokio::runtime::Builder::new_current_thread()
                .on_thread_park(move || {
                    if let Some(send) = drained.lock().unwrap().take() {
                        let _ = send.send(());
                    }
                })
                .build()
                .unwrap();
            #[cfg(target_os = "macos")]
            let file_drop = crate::media::FileDrop::new(
                &ui,
                &crate::Ui::default(),
                &mpsc::unbounded_channel().0,
                &active.ports.navigation,
            );
            let workspace = ManagedWorkspace::attach(
                &ui,
                relay.handle(),
                &dispatch,
                active.clone().into(),
                accounts.login.borrow().add_gate(),
                #[cfg(target_os = "macos")]
                &file_drop,
            )
            .unwrap();
            let (start, wait) = sync_channel::channel();
            let (stop, stopped) = oneshot::channel();
            let relay_task = runtime.spawn_blocking(move || {
                if wait.recv().is_ok() {
                    let _ = relay.block_on(stopped);
                }
            });
            workspace.render(&ui, &dispatch, &active.activation, view);
            accounts.refresh(&ui, runtime, &dispatch, Some(&workspace.foreground));
            let workspace = Rc::new(RefCell::new(Some(workspace)));
            login_form::wire_managed(&ui, runtime, dispatch.clone(), accounts.login.clone());
            wire_managed_add(
                &ui,
                runtime,
                dispatch.clone(),
                workspace.clone(),
                accounts.clone(),
            );
            let controls = ui.global::<Accounts>();
            until(|| controls.get_can_add()).await;
            ui.set_draft(EDIT.into());
            ui.invoke_change_draft(EDIT.into(), false);
            let destination = Destination {
                room: ROOM.into(),
                root: None,
            };
            assert_eq!(
                workspace
                    .borrow()
                    .as_ref()
                    .unwrap()
                    .state
                    .lock()
                    .unwrap()
                    .pending[&destination]
                    .text,
                EDIT
            );

            ui.invoke_open_accounts();
            assert!(ui.get_accounts_open());
            let navigation = &active.ports.navigation;
            let before_add = navigation.load(Ordering::Acquire);
            controls.invoke_add_account();
            assert!(!ui.get_account_add_open());
            let add_intent = navigation.load(Ordering::Acquire);
            assert_ne!(add_intent, before_add);
            crate::wait_for_add_form(&ui).await;
            assert!(ui.get_account_add_open());
            {
                let workspace = workspace.borrow();
                let state = workspace.as_ref().unwrap().state.lock().unwrap();
                assert_eq!(state.view.intent, add_intent);
                assert_eq!(state.view.selection, selection);
            }
            // The navigation reply is ordered after the forwarded edit on A's
            // worker queue. The original UI relay remains unpolled here.
            assert!(dispatch.check_drafts().await);
            assert_eq!(store.try_draft(ROOM, None).unwrap(), EDIT);
            start.send(()).unwrap();
            ready.await.unwrap();

            ui.invoke_login(server.into(), "bob".into(), "fixture-password-b".into());
            until(|| ui.get_account_add_mfa_required() && !ui.get_account_add_busy()).await;
            ui.invoke_cancel_verification();
            assert!(!ui.get_account_add_open());
            assert!(!ui.get_account_add_mfa_required());
            assert!(ui.get_accounts_open());
            assert!(dispatch.is_foreground(&active.activation));
            assert_eq!(navigation.load(Ordering::Acquire), add_intent);
            let index = FakeCatalog.index().unwrap();
            assert_eq!(index.active.as_ref(), Some(&handle));
            assert_eq!(index.profiles, [handle]);
            assert_eq!(ui.get_draft().as_str(), EDIT);
            assert!(dispatch.check_drafts().await);
            let persisted = store.try_draft(ROOM, None).unwrap();

            assert!(dispatch.stop(ExitMode::Save).await);
            assert!(task.await.unwrap().is_none());
            stop.send(()).unwrap();
            relay_task.await.unwrap();
            ui.hide().unwrap();
            assert_eq!(
                persisted, EDIT,
                "MFA Cancel must preserve the already accepted edit on disk"
            );
        })
        .await;
}

async fn until(ready: impl Fn() -> bool) {
    loop {
        mock_elapsed_time(Duration::from_millis(32));
        if ready() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}
