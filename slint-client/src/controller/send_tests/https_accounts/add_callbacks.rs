use super::*;
use crate::{
    Accounts, ManagedAccounts, ManagedWorkspace, Postroom, apply_managed_event, login_form,
    shutdown::Shutdown, wire_managed_add, wire_managed_switch,
};
use i_slint_backend_testing::{init_integration_test_with_mock_time, mock_elapsed_time};
use slint::{ComponentHandle, Model, PhysicalSize};
use std::{
    cell::{Cell, RefCell},
    io::Write,
    rc::Rc,
    time::Duration,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum AddProbe {
    NumericLoopback,
    DnsSwitch,
}

#[test]
#[ignore = "starts an isolated loopback TLS fixture and a headless window"]
fn https_add_then_switch_back_through_account_callbacks() {
    run(AddProbe::NumericLoopback, "add");
}

#[test]
#[ignore = "starts an isolated DNS HTTPS fixture and a headless window"]
fn same_dns_https_add_rejects_duplicate_and_switches_distinct_users() {
    run(AddProbe::DnsSwitch, "same-dns-https");
}

fn run(probe: AddProbe, mode: &str) {
    let Some(trust) = std::env::var_os("POSTROOM_TEST_TLS_TRUST") else {
        run_https_fixture(mode);
        return;
    };
    assert_eq!(trust.to_str(), Some("trusted"));
    let server = std::env::var("POSTROOM_TEST_HTTPS_INSTALLATION").unwrap();
    let address = Client::browser_workspace(&server).unwrap();
    assert_eq!(address.scheme(), "https");
    let host = if probe == AddProbe::NumericLoopback {
        "127.0.0.1"
    } else {
        "postroom-a.localhost"
    };
    assert_eq!(address.host_str(), Some(host));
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
        let result = timeout(WAIT * 4, exercise(&handle, &server, probe)).await;
        slint::quit_event_loop().unwrap();
        result.expect("HTTPS Add and Switch did not complete");
    })
    .unwrap();
    slint::run_event_loop_until_quit().unwrap();
}

async fn exercise(runtime: &tokio::runtime::Handle, server: &str, probe: AddProbe) {
    const SOURCE_DRAFT: &str = "A draft before adding B";
    const TARGET_DRAFT: &str = "B draft in the same room";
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

            let expect_refusal = Cell::new(false);
            let saw_refusal = Rc::new(Cell::new(false));
            let apply = |event| {
                if let Event::Failed(error) = &event {
                    assert!(
                        expect_refusal.get(),
                        "unexpected account workflow failure: {error}"
                    );
                    assert_eq!(
                        error,
                        &mm_client::Error::Http(401u16.try_into().unwrap()).to_string()
                    );
                    saw_refusal.set(true);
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
            if probe == AddProbe::DnsSwitch {
                ui.invoke_login(server.into(), "bob".into(), "fixture-password-mfa".into());
                until(&|| ui.get_account_add_mfa_required() && !ui.get_account_add_busy()).await;
                controls.invoke_cancel_add();
                until(&|| !ui.get_account_add_open() && ui.get_draft() == SOURCE_DRAFT).await;
                assert!(dispatch.is_foreground(&a1.activation));
                assert!(FakeCatalog.load(&b_handle).unwrap().is_none());

                controls.invoke_add_account();
                crate::wait_for_add_form(&ui).await;
                ui.invoke_login(server.into(), "alice".into(), "fixture-password-a".into());
                until(&|| !ui.get_account_add_busy() && !ui.get_account_add_error().is_empty())
                    .await;
                assert!(ui.get_account_add_open());
                assert_eq!(
                    ui.get_account_add_error().as_str(),
                    "A controller still owns this account’s drafts."
                );
                assert_eq!(
                    FakeCatalog.index().unwrap().active.as_ref(),
                    Some(&a_handle)
                );
                assert_eq!(FakeCatalog.index().unwrap().profiles, [a_handle.clone()]);
                assert_eq!(
                    FakeCatalog.load(&a_handle).unwrap().unwrap().token,
                    "fixture-a"
                );
                assert!(dispatch.is_foreground(&a1.activation));
            }
            ui.invoke_login(server.into(), "bob".into(), "fixture-password-b".into());
            assert!(
                ui.get_account_add_busy(),
                "Add B was rejected before Login: {}",
                ui.get_account_add_error()
            );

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
            let active_visit = || {
                workspace
                    .borrow()
                    .as_ref()
                    .unwrap()
                    .foreground
                    .activation
                    .clone()
            };
            let b1 = active_visit();
            assert!(!dispatch.is_foreground(&a1.activation));
            let index = FakeCatalog.index().unwrap();
            assert_eq!(index.profiles, [a_handle.clone(), b_handle.clone()]);
            assert_eq!(index.active.as_ref(), Some(&b_handle));
            assert_eq!(FakeCatalog.load(&b_handle).unwrap().unwrap().user_id, "b");
            assert!(ui.get_draft().is_empty());
            if probe == AddProbe::DnsSwitch {
                assert_eq!(
                    FakeCatalog.load(&b_handle).unwrap().unwrap().token,
                    "fixture-b"
                );
                ui.invoke_change_draft(TARGET_DRAFT.into(), false);
            }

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
            let a2 = active_visit();
            assert_eq!(a2.worker_id(), a1.activation.worker_id());
            assert_ne!(a2, a1.activation);
            assert!(!dispatch.is_foreground(&b1));

            if probe == AddProbe::DnsSwitch {
                let switch_to_b = || {
                    controls.get_rows().iter().find(|row| {
                        row.login == "bob" && !row.active && row.remembered && row.state == "online"
                    })
                };
                until(&|| !controls.get_busy() && switch_to_b().is_some()).await;
                ui.invoke_open_accounts();
                assert!(ui.get_accounts_open());
                let selected = FakeCatalog.index().unwrap();
                let (release, held) = tokio::sync::oneshot::channel();
                let held = RefCell::new(Some(held));
                let publication = Rc::new(Cell::new(None));
                accounts.refresh_gate.replace(Some(Box::new({
                    let (saw_refusal, activation, publication) =
                        (saw_refusal.clone(), a2.clone(), publication.clone());
                    move |refresh| {
                        if !saw_refusal.get() || refresh.activation.as_ref() != Some(&activation) {
                            return None;
                        }
                        let wait = held.borrow_mut().take()?;
                        publication.set(Some(refresh.publication));
                        Some(wait)
                    }
                })));
                let revoke_b = std::env::var_os("POSTROOM_TEST_SAME_DNS_REVOKE_B").unwrap();
                std::fs::write(revoke_b, b"").unwrap();
                expect_refusal.set(true);
                controls.invoke_switch_account(switch_to_b().unwrap().key);
                let previously_ready_to_stop = || saw_refusal.get() && !ui.get_busy();
                until(&|| previously_ready_to_stop() && publication.get().is_some()).await;
                let publication = publication.get().unwrap();
                assert!(previously_ready_to_stop());
                assert_eq!(accounts.publication.get(), publication);
                assert!(controls.get_busy());
                assert!(controls.get_row_publication().is_empty());
                assert!(!controls.get_recheck_available());
                // The old predicate is true while the exact refresh has yet to start.
                writeln!(
                    std::io::stderr(),
                    "D01_ACCOUNTS_REFRESH_HELD_OLD_STOP_READY"
                )
                .unwrap();

                accounts.refresh_gate.replace(None);
                release.send(()).unwrap();
                let publication = publication.to_string();
                until(&|| controls.get_row_publication().as_str() == publication).await;
                let rows: Vec<_> = controls.get_rows().iter().collect();
                assert_eq!(rows.len(), 2);
                assert!(rows.iter().any(|row| {
                    row.active && row.remembered && row.login == "alice" && row.state == "online"
                }));
                assert!(rows.iter().any(|row| {
                    !row.active && row.remembered && row.label == "b" && row.state == "unavailable"
                }));
                assert!(controls.get_recheck_available());
                writeln!(
                    std::io::stderr(),
                    "D01_ACCOUNTS_REFRESH_PUBLISHED_BEFORE_STOP"
                )
                .unwrap();
                let after = FakeCatalog.index().unwrap();
                assert_eq!(after.active, selected.active);
                assert_eq!(after.active_revision, selected.active_revision);
                assert!(dispatch.is_foreground(&a2));
                assert_eq!(ui.get_draft().as_str(), SOURCE_DRAFT);
            }
            assert!(dispatch.stop(ExitMode::Save).await);
            assert!(task.await.unwrap().is_none());
            if probe == AddProbe::DnsSwitch {
                for (handle, user, text) in [
                    (&a_handle, "a", SOURCE_DRAFT),
                    (&b_handle, "b", TARGET_DRAFT),
                ] {
                    let store = FakeCatalog
                        .open_local_state(handle, server, user)
                        .unwrap()
                        .unwrap();
                    assert_eq!(store.try_draft(ROOM, None).unwrap(), text);
                    assert!(store.pending_sends().unwrap().is_empty());
                }
            }
            ui.hide().unwrap();
        })
        .await;
}
