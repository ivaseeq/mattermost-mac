use super::*;
use crate::{
    Accounts, ManagedAccounts, ManagedWorkspace, Postroom, apply_managed_event, login_form,
    shutdown::Shutdown, wire_managed_add, wire_managed_switch,
};
use i_slint_backend_testing::{init_integration_test_with_mock_time, mock_elapsed_time};
use slint::{ComponentHandle, Model, PhysicalSize};
use std::{cell::RefCell, rc::Rc, time::Duration};

#[test]
#[ignore = "starts an isolated loopback TLS fixture and a headless window"]
fn https_add_then_switch_back_through_account_callbacks() {
    let Some(trust) = std::env::var_os("POSTROOM_TEST_TLS_TRUST") else {
        run_https_fixture("add");
        return;
    };
    assert_eq!(trust.to_str(), Some("trusted"));
    let server = std::env::var("POSTROOM_TEST_HTTPS_INSTALLATION").unwrap();
    let address = Client::browser_workspace(&server).unwrap();
    assert_eq!(address.scheme(), "https");
    assert_eq!(address.host_str(), Some("127.0.0.1"));
    assert!(address.port().is_some_and(|port| port >= 1024));
    assert_eq!(address.path(), "/mattermost");
    assert_eq!(address.as_str(), server);

    init_integration_test_with_mock_time();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    let handle = runtime.handle().clone();
    slint::spawn_local(async move {
        let result = timeout(WAIT * 4, exercise(&handle, &server)).await;
        slint::quit_event_loop().unwrap();
        result.expect("HTTPS Add and Switch did not complete");
    })
    .unwrap();
    slint::run_event_loop_until_quit().unwrap();
}

async fn exercise(runtime: &tokio::runtime::Handle, server: &str) {
    const SOURCE_DRAFT: &str = "A draft before adding B";
    let a_handle = session_handle(1, 1);
    let b_handle = session_handle(2, 1);
    let saved = |id: &str, token: &str, login_session| SavedSession {
        server: server.into(),
        user_id: id.into(),
        token: token.into(),
        login_session,
    };
    let profile = SharedProfile::new(vec![(a_handle.clone(), saved("a", "fixture-a", false))]);
    profile.allow_manual_login(b_handle.clone(), saved("b", "fixture-b", true));
    profile
        .scope(async {
            let a = Client::resume_saved(server, "fixture-a", "a", false)
                .await
                .unwrap();
            let (dispatch, mut events, task) =
                account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                    ForegroundPorts::default()
                });
            let (a1, view) = visit(&dispatch, &mut events, None, &a_handle, &a).await;
            let ui = Postroom::new().unwrap();
            ui.window().set_size(PhysicalSize::new(640, 500));
            ui.show().unwrap();
            let accounts = Rc::new(ManagedAccounts::default());
            let workspace = Rc::new(RefCell::new(None::<ManagedWorkspace>));
            let shutdown = Shutdown::default();
            #[cfg(target_os = "macos")]
            let file_drop = crate::media::FileDrop::new(
                &ui,
                &crate::Ui::default(),
                &mpsc::unbounded_channel().0,
                &a1.ports.navigation,
            );
            login_form::wire_managed(&ui, runtime, dispatch.clone(), accounts.login.clone());
            wire_managed_add(
                &ui,
                runtime,
                dispatch.clone(),
                workspace.clone(),
                accounts.clone(),
            );
            wire_managed_switch(&ui, dispatch.clone(), workspace.clone(), accounts.clone());

            let apply = |event| {
                if let Event::Failed(error) = &event {
                    panic!("account workflow failed: {error}");
                }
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
            apply(Event::Foreground(Some(a1.clone())));
            apply(Event::Snapshot(a1.activation.clone(), view));
            let mut until = async |ready: &dyn Fn() -> bool| {
                loop {
                    while let Ok(event) = events.try_recv() {
                        apply(event);
                    }
                    mock_elapsed_time(Duration::from_millis(32));
                    if ready() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            let controls = ui.global::<Accounts>();
            until(&|| controls.get_can_add() && !ui.get_busy() && ui.get_selected_room() == ROOM)
                .await;
            ui.invoke_change_draft(SOURCE_DRAFT.into(), false);
            ui.invoke_open_accounts();
            assert!(ui.get_accounts_open());
            controls.invoke_add_account();
            crate::wait_for_add_form(&ui).await;
            assert!(ui.get_account_add_open());
            assert_eq!(FakeCatalog.index().unwrap().profiles, [a_handle.clone()]);
            assert!(FakeCatalog.load(&b_handle).unwrap().is_none());
            ui.invoke_login(server.into(), "bob".into(), "fixture-password-b".into());
            assert!(ui.get_account_add_busy());

            let selected = |handle: &SessionHandle| {
                ui.get_signed_in()
                    && !ui.get_busy()
                    && !ui.get_account_add_open()
                    && ui.get_selected_room() == ROOM
                    && workspace
                        .borrow()
                        .as_ref()
                        .is_some_and(|active| active.foreground.remembered.as_ref() == Some(handle))
            };
            let switch_to_a = || {
                controls.get_rows().iter().find(|row| {
                    row.login == "alice" && !row.active && row.remembered && row.state == "online"
                })
            };
            until(&|| selected(&b_handle) && !controls.get_busy() && switch_to_a().is_some()).await;
            let index = FakeCatalog.index().unwrap();
            assert_eq!(index.profiles, [a_handle.clone(), b_handle.clone()]);
            assert_eq!(index.active.as_ref(), Some(&b_handle));
            assert_eq!(FakeCatalog.load(&b_handle).unwrap().unwrap().user_id, "b");
            assert!(ui.get_draft().is_empty());

            ui.invoke_open_accounts();
            assert!(ui.get_accounts_open());
            let row = switch_to_a().unwrap();
            assert!(!row.key.is_empty());
            controls.invoke_switch_account(row.key);
            until(&|| selected(&a_handle) && ui.get_draft() == SOURCE_DRAFT).await;
            assert_eq!(
                FakeCatalog.index().unwrap().active.as_ref(),
                Some(&a_handle)
            );
            assert!(dispatch.stop(ExitMode::Save).await);
            assert!(task.await.unwrap().is_none());
            ui.hide().unwrap();
        })
        .await;
}
