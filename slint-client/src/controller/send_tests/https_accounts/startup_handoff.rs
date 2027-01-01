use super::*;
use crate::{
    Accounts, Postroom, ReaderRoute, StartupAdmission, Ui, WorkspaceOwner, WorkspaceOwnership,
    controller, login_form, render, shutdown, startup_handoff_ready, verify_workspace_handoff,
    wait_for_startup_handoff, watch_startup_handoff_ui,
};
use i_slint_backend_testing::{init_integration_test_with_mock_time, mock_elapsed_time};
use slint::{ComponentHandle, Model, PhysicalSize};
use std::{
    cell::Cell,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

#[test]
#[ignore = "starts an isolated loopback TLS fixture and a headless window"]
fn ordinary_numeric_https_resume_transfers_to_add() {
    run_startup("startup-handoff", AddOutcome::CancelBeforeLogin);
}

#[test]
#[ignore = "starts two isolated loopback TLS installations and a headless window"]
fn ordinary_https_add_and_switch_isolate_identical_ids() {
    run_startup("two-installations", AddOutcome::Switch);
}

#[test]
#[ignore = "starts two isolated loopback TLS installations and a headless window"]
fn ordinary_https_mfa_cancel_preserves_source_draft() {
    run_startup("ordinary-mfa-cancel", AddOutcome::CancelMfa);
}

#[test]
#[ignore = "starts two isolated loopback TLS installations and a headless window"]
fn ordinary_https_add_login_error_preserves_source_draft() {
    run_startup("ordinary-login-error", AddOutcome::LoginError);
}

#[test]
#[ignore = "requires two fixed loopback DNS aliases and a headless window"]
fn dns_https_add_switch_and_reject_bad_peer_certificates() {
    let Ok(case) = std::env::var("POSTROOM_TEST_DNS_CASE") else {
        run_https_fixture("dns-https");
        return;
    };
    let outcome = match case.as_str() {
        "trusted" => AddOutcome::SwitchAndRestore,
        "first-login" => AddOutcome::Switch,
        "bad-san" | "bad-ca" => AddOutcome::LoginError,
        _ => panic!("unknown DNS HTTPS fixture case"),
    };
    run_startup("dns-https", outcome);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AddOutcome {
    CancelBeforeLogin,
    Switch,
    SwitchAndRestore,
    CancelMfa,
    LoginError,
}

fn run_startup(mode: &str, outcome: AddOutcome) {
    let Some(trust) = std::env::var_os("POSTROOM_TEST_TLS_TRUST") else {
        run_https_fixture(mode);
        return;
    };
    assert_eq!(trust.to_str(), Some("trusted"));
    let server = std::env::var("POSTROOM_TEST_HTTPS_INSTALLATION").unwrap();
    check_installation(&server, "postroom-a.localhost");
    let second = (outcome != AddOutcome::CancelBeforeLogin).then(|| {
        let second = std::env::var("POSTROOM_TEST_HTTPS_SECOND_INSTALLATION").unwrap();
        check_installation(&second, "postroom-b.localhost");
        assert_ne!(second, server);
        second
    });
    assert!(!std::env::args_os().any(|arg| arg == "--verify-owner-handoff"));

    init_integration_test_with_mock_time();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    let handle = runtime.handle().clone();
    slint::spawn_local(async move {
        let stage = Cell::new("setup");
        let result = timeout(
            WAIT * 4,
            exercise(&handle, &server, second.as_deref(), outcome, &stage),
        )
        .await;
        slint::quit_event_loop().unwrap();
        assert!(
            result.is_ok(),
            "ordinary HTTPS account workflow timed out at {}",
            stage.get()
        );
    })
    .unwrap();
    slint::run_event_loop_until_quit().unwrap();
}

fn check_installation(server: &str, dns_host: &str) {
    let address = Client::browser_workspace(server).unwrap();
    assert_eq!(address.as_str(), server);
    assert_eq!(address.scheme(), "https");
    let host = if std::env::var_os("POSTROOM_TEST_DNS_CASE").is_some() {
        dns_host
    } else {
        "127.0.0.1"
    };
    assert_eq!(address.host_str(), Some(host));
    assert!(address.port().is_some_and(|port| port >= 1024));
    assert_eq!(address.path(), "/mattermost");
}

async fn wait_until(ready: impl Fn() -> bool) {
    while !ready() {
        tokio::time::sleep(Duration::from_millis(5)).await;
        mock_elapsed_time(Duration::from_millis(32));
    }
}

async fn exercise(
    runtime: &tokio::runtime::Handle,
    server: &str,
    second: Option<&str>,
    outcome: AddOutcome,
    stage: &Cell<&'static str>,
) {
    const DRAFT: &str = "last accepted HTTPS draft before owner transfer";
    const LAST_A: &str = "A edit immediately before Add";
    const DRAFT_B: &str = "B edit in the identically named channel";
    const RETAINED_A: &str = "Final A input accepted at the 401 handoff";
    let account = session_handle(1, 1);
    let b_handle = session_handle(2, 1);
    let user = if second.is_some() { "shared-user" } else { "a" };
    let first_login = std::env::var("POSTROOM_TEST_DNS_CASE").as_deref() == Ok("first-login");
    let saved_a = SavedSession {
        server: server.into(),
        user_id: user.into(),
        token: "fixture-a".into(),
        login_session: first_login,
    };
    let profile = if first_login {
        let profile = SharedProfile::new(Vec::new());
        profile.allow_manual_login(account.clone(), saved_a);
        profile
    } else {
        SharedProfile::new(vec![(account.clone(), saved_a)])
    };
    let offer_b = || {
        if let Some(second) = second {
            profile.allow_second_https_fixture_login(
                b_handle.clone(),
                SavedSession {
                    server: second.into(),
                    user_id: user.into(),
                    token: "fixture-b".into(),
                    login_session: true,
                },
            );
        }
    };
    if !first_login {
        offer_b();
    }
    let run = async {
        if first_login {
            let index = FakeCatalog.index().unwrap();
            assert!(index.active.is_none() && index.profiles.is_empty());
        } else {
            assert!(FakeCatalog.set_active(&account).unwrap());
        }
        let state = Ui::default();
        let ui = Postroom::new().unwrap();
        ui.window().set_size(PhysicalSize::new(640, 500));
        ui.show().unwrap();
        let ports = ForegroundPorts::default();
        let source = ports.clone();
        let (commands, requests) = mpsc::unbounded_channel();
        let (publish, mut views) = mpsc::unbounded_channel::<Arc<Snapshot>>();
        let owner = WorkspaceOwnership::new(profile.spawn(controller::run(
            requests,
            move |view| {
                let _ = publish.send(view);
            },
            source.slot,
            source.navigation,
            source.visibility,
            source.posting_visibility,
            source.draft_display,
            mpsc::channel(1).0,
        )));
        login_form::wire_legacy(&ui, &state, &commands);
        crate::wire_workspace(&ui, runtime, &state, &ports, &commands);
        let changes = watch_startup_handoff_ui(&ui, &ports.visibility);
        if first_login {
            stage.set("first_manual_login_snapshot");
            ui.invoke_login(server.into(), "alice".into(), "fixture-password-a".into());
        } else {
            stage.set("legacy_resume_snapshot");
            assert!(commands.send(Command::Resume).is_ok());
        }
        let view = loop {
            let view = views.recv().await.expect("legacy HTTPS worker stopped");
            if startup_handoff_ready(&view, false)
                && view.selection.room.as_deref() == Some(ROOM)
                && view
                    .history_address
                    .as_ref()
                    .is_some_and(|address| address.room == ROOM)
            {
                break view;
            }
        };
        assert_eq!(view.server, server);
        let index = FakeCatalog.index().unwrap();
        assert_eq!(index.active.as_ref(), Some(&account));
        assert_eq!(index.profiles.as_slice(), std::slice::from_ref(&account));
        if first_login {
            offer_b();
        }
        assert_eq!(view.resumed_remembered.as_ref(), Some(&account));
        let epoch = view.epoch;
        render(&ui, &state, &ports.navigation, &ports.visibility, view);
        mock_elapsed_time(Duration::from_millis(32));

        // This is the ordinary startup admission branch. It rechecks the
        // remembered catalog and keeps the exact selection for the transfer.
        stage.set("confirm_startup_admission");
        let (_, admission) = wait_for_startup_handoff(
            &ui.as_weak(),
            &state,
            epoch,
            false,
            changes,
            |view| async move { startup_handoff_selection(&view, false).await },
        )
        .await
        .expect("numeric loopback HTTPS must qualify for ordinary handoff");
        let StartupAdmission::Remembered(confirmed) = &admission else {
            panic!("ordinary Resume must transfer a remembered owner");
        };
        assert_eq!(confirmed.active, index.active);
        assert_eq!(confirmed.active_revision, index.active_revision);

        let editor_ready = |expected: &str| {
            ui.get_signed_in()
                && !ui.get_busy()
                && ui.get_server_address().as_str() == expected
                && ui.get_account_label().as_str() == "alice"
                && ui.get_selected_team().as_str() == "shared-team"
                && ui.get_selected_room().as_str() == ROOM
                && ui.get_channel_readable()
                && !crate::retained_drafts::editor_writing(&ui, false)
        };
        stage.set("legacy_editor_ready");
        wait_until(|| editor_ready(server)).await;
        ui.set_draft(DRAFT.into());
        ui.invoke_change_draft(DRAFT.into(), false);
        let editor = Destination {
            room: ROOM.into(),
            root: None,
        };
        assert_eq!(state.lock().unwrap().pending[&editor].text, DRAFT);
        #[cfg(target_os = "macos")]
        let file_drop = crate::media::FileDrop::new(&ui, &state, &commands, &ports.navigation);
        stage.set("transfer_writer_to_managed");
        verify_workspace_handoff(
            &ui,
            runtime,
            &owner,
            &state,
            &commands,
            &ports,
            Rc::new(shutdown::Shutdown::default()),
            ReaderRoute::default(),
            epoch,
            admission,
            #[cfg(target_os = "macos")]
            &file_drop,
        )
        .await;
        assert!(commands.is_closed());
        assert!(ports.slot.lock().unwrap().is_none());

        let controls = ui.global::<Accounts>();
        // Accounts can verify A before the managed worker has published
        // its confirmed timeline. Wait for both the offer and the editor.
        stage.set("managed_editor_and_add_offer");
        wait_until(|| controls.get_can_add() && editor_ready(server)).await;
        assert_eq!(ui.get_selected_room().as_str(), ROOM);
        assert_eq!(ui.get_draft().as_str(), DRAFT);
        let expected_a = if second.is_some() {
            ui.set_draft(LAST_A.into());
            ui.invoke_change_draft(LAST_A.into(), false);
            LAST_A
        } else {
            DRAFT
        };
        ui.invoke_open_accounts();
        assert!(ui.get_accounts_open());
        controls.invoke_add_account();
        stage.set("add_form_open");
        crate::wait_for_add_form(&ui).await;
        assert!(!ui.get_channel_readable());

        if let Some(second) = second {
            ui.invoke_login(second.into(), "alice".into(), "fixture-password-b".into());
            assert!(ui.get_account_add_busy());
        }
        if matches!(outcome, AddOutcome::Switch | AddOutcome::SwitchAndRestore) {
            let second = second.unwrap();
            let switch_to_a = || {
                controls.get_rows().iter().find(|row| {
                    row.server.as_str() == server
                        && !row.active
                        && row.remembered
                        && row.state == "online"
                })
            };
            stage.set("b_editor_and_verified_return_switch");
            wait_until(|| editor_ready(second) && !controls.get_busy() && switch_to_a().is_some())
                .await;
            let added = FakeCatalog.index().unwrap();
            assert_eq!(added.active.as_ref(), Some(&b_handle));
            assert_eq!(added.profiles, [account.clone(), b_handle.clone()]);
            let saved_b = FakeCatalog.load(&b_handle).unwrap().unwrap();
            assert_eq!(saved_b.server, second);
            assert_eq!(saved_b.user_id, user);
            assert!(ui.get_draft().is_empty(), "B must not inherit A's draft");

            ui.set_draft(DRAFT_B.into());
            ui.invoke_change_draft(DRAFT_B.into(), false);
            ui.invoke_open_accounts();
            assert!(ui.get_accounts_open());
            let row = switch_to_a().unwrap();
            assert!(!row.key.is_empty());
            ui.invoke_close_accounts();
            stage.set("switch_back_to_a");
            controls.invoke_switch_account(row.key);
            wait_until(|| editor_ready(server)).await;
            assert_eq!(FakeCatalog.index().unwrap().active.as_ref(), Some(&account));
            assert_eq!(ui.get_draft().as_str(), expected_a);
        } else {
            match outcome {
                AddOutcome::CancelMfa => {
                    stage.set("add_mfa_challenge");
                    wait_until(|| ui.get_account_add_mfa_required() && !ui.get_account_add_busy())
                        .await;
                    assert!(ui.get_account_add_open());
                    assert!(FakeCatalog.load(&b_handle).unwrap().is_none());
                    ui.invoke_cancel_verification();
                }
                AddOutcome::LoginError => {
                    stage.set("add_login_refusal");
                    wait_until(|| {
                        !ui.get_account_add_busy() && !ui.get_account_add_error().is_empty()
                    })
                    .await;
                    assert!(ui.get_account_add_open());
                    assert!(!ui.get_account_add_mfa_required());
                    assert!(!ui.get_channel_readable());
                    assert!(FakeCatalog.load(&b_handle).unwrap().is_none());
                    controls.invoke_cancel_add();
                }
                AddOutcome::CancelBeforeLogin => controls.invoke_cancel_add(),
                AddOutcome::Switch | AddOutcome::SwitchAndRestore => unreachable!(),
            }
            assert!(!ui.get_account_add_open() && ui.get_accounts_open());
            assert!(!ui.get_account_add_mfa_required());
            assert!(ui.get_account_add_error().is_empty());
            let current = FakeCatalog.index().unwrap();
            assert_eq!(current.active, index.active);
            assert_eq!(current.active_revision, index.active_revision);
            assert_eq!(current.profiles, [account.clone()]);
            assert!(FakeCatalog.load(&b_handle).unwrap().is_none());
            ui.invoke_close_accounts();
            stage.set("cancel_returns_to_a_editor");
            wait_until(|| editor_ready(server)).await;
            assert_eq!(ui.get_draft().as_str(), expected_a);
        }

        let (account, expected_a) = if outcome == AddOutcome::SwitchAndRestore {
            let a2 = session_handle(1, 2);
            let second = second.unwrap();
            let store = FakeCatalog
                .open_local_state(&account, server, user)
                .unwrap()
                .unwrap();
            let b_store = FakeCatalog
                .open_local_state(&b_handle, second, user)
                .unwrap()
                .unwrap();
            stage.set("persist_both_drafts_before_expiry");
            wait_until(|| {
                store.try_draft(ROOM, None).unwrap() == LAST_A
                    && b_store.try_draft(ROOM, None).unwrap() == DRAFT_B
            })
            .await;
            let b_pending = b_store.pending_sends().unwrap();
            // The test observes a genuinely retained edit rather than
            // mistaking a previously saved draft for a successful Restore.
            ui.set_draft("".into());
            ui.invoke_change_draft("".into(), false);
            stage.set("clear_a_fixture_draft_on_disk");
            wait_until(|| store.try_draft(ROOM, None).unwrap().is_empty()).await;
            profile.allow_manual_login(
                a2.clone(),
                SavedSession {
                    server: server.into(),
                    user_id: user.into(),
                    token: "fixture-a-renewed".into(),
                    login_session: true,
                },
            );
            crate::BEFORE_MANAGED_VACANCY.with(|hook| {
                assert!(
                    hook.replace(Some(|ui| {
                        assert!(ui.get_signed_in());
                        assert!(ui.get_draft().is_empty());
                        assert_eq!(ui.get_selected_room().as_str(), ROOM);
                        ui.set_draft(RETAINED_A.into());
                        ui.invoke_change_draft(RETAINED_A.into(), false);
                    }))
                    .is_none()
                );
            });
            let marker = std::env::var_os("POSTROOM_TEST_DNS_EXPIRE").unwrap();
            std::fs::write(marker, b"expire").unwrap();
            stage.set("await_expiry_vacancy");
            ui.invoke_refresh();
            wait_until(|| !ui.get_signed_in() && !ui.get_busy()).await;
            assert!(crate::BEFORE_MANAGED_VACANCY.with(|hook| hook.borrow().is_none()));
            // The vacant event clears the old publication and releases the
            // window before the catalog refresh binds the new Login scope.
            stage.set("vacant_login_scope_published");
            wait_until(|| !controls.get_row_publication().is_empty()).await;
            stage.set("renewed_login_callback");
            ui.invoke_login(
                server.into(),
                "alice".into(),
                "fixture-password-renewed".into(),
            );
            assert!(
                ui.get_busy(),
                "the renewed Login callback must accept the request"
            );
            stage.set("renewed_login_exact_selected_generation");
            wait_until(|| {
                ui.get_signed_in() && FakeCatalog.index().unwrap().active.as_ref() == Some(&a2)
            })
            .await;
            stage.set("renewed_a_editor_ready");
            wait_until(|| editor_ready(server)).await;
            assert!(ui.get_draft().is_empty());
            assert!(FakeCatalog.load(&account).unwrap().is_none());
            let reopened = FakeCatalog
                .open_local_state(&a2, server, user)
                .unwrap()
                .unwrap();
            assert!(reopened.try_draft(ROOM, None).unwrap().is_empty());
            stage.set("retained_offer_for_renewed_a");
            let panel = ui.global::<crate::RetainedDrafts>();
            wait_until(|| panel.get_channel()).await;
            stage.set("review_exact_empty_editor");
            ui.invoke_review_retained_draft(false);
            wait_until(|| {
                ui.get_retained_draft_open() && panel.get_phase() == 1 && panel.get_can_restore()
            })
            .await;
            stage.set("restore_disk_and_editor");
            assert!(panel.invoke_restore());
            wait_until(|| !ui.get_retained_draft_open() && ui.get_draft().as_str() == RETAINED_A)
                .await;
            assert_eq!(reopened.try_draft(ROOM, None).unwrap(), RETAINED_A);
            assert!(reopened.pending_sends().unwrap().is_empty());
            assert_eq!(b_store.try_draft(ROOM, None).unwrap(), DRAFT_B);
            assert_eq!(b_store.pending_sends().unwrap(), b_pending);
            (a2, RETAINED_A)
        } else {
            (account, expected_a)
        };
        stage.set("take_managed_owner_for_shutdown");
        let WorkspaceOwner::Managed(dispatch) = owner.take_for_shutdown().await else {
            panic!("ordinary HTTPS Resume lost its managed writer");
        };
        stage.set("check_managed_drafts");
        let started = Instant::now();
        if !dispatch.check_drafts().await {
            let check_ms = started.elapsed().as_millis();
            // The first refusal still fails the test. A confirmed ordinary Save
            // separates delayed persistence from loss of the latest accepted edit.
            stage.set("stop_after_draft_check_refusal");
            let stop_started = Instant::now();
            let stopped = dispatch.stop(ExitMode::Save).await;
            let stop_ms = stop_started.elapsed().as_millis();
            let (draft, outbox) = if stopped {
                match FakeCatalog.open_local_state(&account, server, user) {
                    Ok(Some(store)) => {
                        let draft = match store.try_draft(ROOM, None) {
                            Ok(text) if text == expected_a => "latest",
                            Ok(text) if text == DRAFT => "before-add",
                            Ok(text) if text.is_empty() => "empty",
                            Ok(_) => "different",
                            Err(_) => "read-failed",
                        };
                        let outbox = match store.pending_sends() {
                            Ok(sends) if sends.is_empty() => "empty",
                            Ok(_) => "nonempty",
                            Err(_) => "read-failed",
                        };
                        (draft, outbox)
                    }
                    Ok(None) => ("scope-unavailable", "unchecked"),
                    Err(_) => ("open-failed", "unchecked"),
                }
            } else {
                ("unchecked", "unchecked")
            };
            panic!(
                "HTTPS draft check refused after {check_ms} ms. Ordinary Save confirmed: {stopped} \
                 ({stop_ms} ms). Source draft after Save: {draft}. Source outbox: {outbox}."
            );
        }
        let assert_draft = |handle: &SessionHandle, server, expected| {
            let store = FakeCatalog
                .open_local_state(handle, server, user)
                .unwrap()
                .unwrap();
            assert_eq!(store.try_draft(ROOM, None).unwrap(), expected);
            assert!(store.pending_sends().unwrap().is_empty());
        };
        assert_draft(&account, server, expected_a);
        if matches!(outcome, AddOutcome::Switch | AddOutcome::SwitchAndRestore) {
            assert_draft(&b_handle, second.unwrap(), DRAFT_B);
        }
        stage.set("stop_managed_writers");
        assert!(dispatch.stop(ExitMode::Save).await);
        assert_draft(&account, server, expected_a);
        if matches!(outcome, AddOutcome::Switch | AddOutcome::SwitchAndRestore) {
            assert_draft(&b_handle, second.unwrap(), DRAFT_B);
        }
        ui.hide().unwrap();
    };
    if second.is_some() {
        profile.scope_two_installation_slint(run).await;
    } else {
        profile.scope(run).await;
    }
}
