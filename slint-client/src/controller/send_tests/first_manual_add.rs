use super::{SAME_ROOM, SAME_TEAM, SAME_USER, Server, WAIT};
use crate::{
    Accounts, Postroom, ReaderRoute, Snapshot, Ui, WorkspaceOwner, WorkspaceOwnership,
    controller::{self, runtime::ForegroundPorts, session_binding::Catalog},
    draft_io::ExitMode,
    login_form, render, shutdown, startup_handoff_selection, verify_workspace_handoff,
    wait_for_startup_handoff, watch_startup_handoff_ui,
};
use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
use local_state::SavedSession;
use slint::{ComponentHandle, Model, PhysicalSize};
use std::{cell::Cell, rc::Rc, sync::Arc, time::Duration};
use tokio::{sync::mpsc, time::timeout};

use super::super::{
    credentials::{FakeCatalog, SharedProfile},
    finish, session_handle,
};

fn saved(server: &Server) -> SavedSession {
    SavedSession {
        server: server.origin.clone(),
        user_id: SAME_USER.into(),
        token: server.token.into(),
        login_session: true,
    }
}

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for the rendered account form"]
fn first_manual_login_can_open_add_without_resume() {
    run_first_manual_add(AddOutcome::Cancel);
}

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered account controls"]
fn first_manual_login_can_add_b_and_switch_back_to_a_without_losing_drafts() {
    run_first_manual_add(AddOutcome::SwitchBack);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AddOutcome {
    Cancel,
    SwitchBack,
}

fn run_first_manual_add(outcome: AddOutcome) {
    if !crate::slint_event_loop_test::enter() {
        return;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    let handle = runtime.handle().clone();
    slint::spawn_local(async move {
        let stage = Cell::new("starting the login fixture");
        let result = timeout(WAIT * 4, exercise(handle, &stage, outcome)).await;
        slint::quit_event_loop().unwrap();
        assert!(
            result.is_ok(),
            "first manual Add timed out while {}",
            stage.get()
        );
    })
    .unwrap();
    slint::run_event_loop_until_quit().unwrap();
}

fn workspace_ready_for_add(ui: &Postroom, server: &str) -> bool {
    editor_ready(ui, server) && ui.global::<Accounts>().get_add_enabled()
}

fn editor_ready(ui: &Postroom, server: &str) -> bool {
    ui.get_signed_in()
        && !ui.get_busy()
        && ui.get_server_address().as_str() == server
        && ui.get_selected_team().as_str() == SAME_TEAM
        && ui.get_selected_room().as_str() == SAME_ROOM
        && ui.get_channel_readable()
}

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for the rendered account form"]
fn first_manual_add_waits_for_the_confirmed_channel() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = Postroom::new().unwrap();
    ui.window().set_size(PhysicalSize::new(640, 500));
    ui.show().unwrap();
    let state = Ui::default();
    let ports = ForegroundPorts::default();
    let server = "http://127.0.0.1:8000/";
    ui.set_server_address(server.into());
    ui.global::<Accounts>().set_can_add(true);

    // A verified Add offer can coexist with the managed worker's
    // incomplete frame. Its signed-in and busy flags alone allow a click.
    let incomplete = Snapshot {
        signed_in: true,
        ..Default::default()
    };
    render(
        &ui,
        &state,
        &ports.navigation,
        &ports.visibility,
        Arc::new(incomplete.clone()),
    );
    assert!(ui.get_signed_in() && !ui.get_busy() && ui.global::<Accounts>().get_can_add());
    assert_eq!(ui.get_selected_room().as_str(), "");
    assert!(!ui.global::<Accounts>().get_add_enabled());
    assert!(!workspace_ready_for_add(&ui, server));

    let mut confirmed = incomplete;
    confirmed.server = server.into();
    confirmed.selection.team = SAME_TEAM.into();
    confirmed.selection.room = Some(SAME_ROOM.into());
    render(
        &ui,
        &state,
        &ports.navigation,
        &ports.visibility,
        Arc::new(confirmed),
    );
    mock_elapsed_time(Duration::from_millis(35));
    assert!(workspace_ready_for_add(&ui, server));
    ui.hide().unwrap();
}

async fn exercise(
    runtime: tokio::runtime::Handle,
    stage: &Cell<&'static str>,
    outcome: AddOutcome,
) {
    const A_DRAFT: &str = "A draft before adding B";
    const B_DRAFT: &str = "B draft in the same channel ID";
    let server = Server::start("first-manual-add-token").await;
    let second = if outcome == AddOutcome::SwitchBack {
        Some(Server::start("first-manual-add-b-token").await)
    } else {
        None
    };
    let account = session_handle(1, 1);
    let b_handle = session_handle(2, 1);
    let profile = SharedProfile::new(Vec::new());
    profile.allow_manual_login(account.clone(), saved(&server));
    let _callback_profile = second
        .as_ref()
        .map(|_| profile.bind_first_loopback_login_slint());

    profile
        .scope(async {
            let initial = FakeCatalog.index().unwrap();
            assert!(initial.profiles.is_empty() && initial.active.is_none());
            let ui = Postroom::new().unwrap();
            slint::select_bundled_translation("en").unwrap();
            ui.window().set_size(PhysicalSize::new(640, 500));
            ui.show().unwrap();
            let state = Ui::default();
            let ports = ForegroundPorts::default();
            let source = ports.clone();
            let (commands, requests) = mpsc::unbounded_channel();
            let (publish, mut views) = mpsc::unbounded_channel::<Arc<Snapshot>>();
            let worker = profile.spawn(controller::run(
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
            ));
            let ownership = WorkspaceOwnership::new(worker);
            login_form::wire_legacy(&ui, &state, &commands);
            let startup_ui = watch_startup_handoff_ui(&ui, &ports.visibility);
            let mut login = server.hold_next_login();
            ui.invoke_login(
                server.origin.as_str().into(),
                "fixture".into(),
                "synthetic-password".into(),
            );
            stage.set("waiting for the Login request");
            login.arrived().await;
            login.release();

            stage.set("waiting for the legacy channel after Login");
            let epoch = loop {
                let view = views.recv().await.expect("manual login controller stopped");
                if view.signed_in && !view.busy && view.selection.room.as_deref() == Some(SAME_ROOM)
                {
                    assert_eq!(view.server, server.origin);
                    let epoch = view.epoch;
                    render(&ui, &state, &ports.navigation, &ports.visibility, view);
                    break epoch;
                }
            };
            let selected = FakeCatalog.index().unwrap();
            assert_eq!(selected.active.as_ref(), Some(&account));
            assert_eq!(selected.profiles.as_slice(), std::slice::from_ref(&account));

            stage.set("checking the remembered Login for handoff");
            let (_, admission) = wait_for_startup_handoff(
                &ui.as_weak(),
                &state,
                epoch,
                false,
                startup_ui,
                |view| async move { startup_handoff_selection(&view, false).await },
            )
            .await
            .expect("the first saved manual login must reach the ordinary Add route");

            #[cfg(target_os = "macos")]
            let file_drop = crate::media::FileDrop::new(&ui, &state, &commands, &ports.navigation);
            stage.set("transferring the first workspace to the dispatcher");
            verify_workspace_handoff(
                &ui,
                &runtime,
                &ownership,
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
            stage.set("waiting for the confirmed managed channel and Add offer");
            while !workspace_ready_for_add(&ui, &server.origin) {
                tokio::time::sleep(Duration::from_millis(10)).await;
                mock_elapsed_time(Duration::from_millis(35));
            }
            if second.is_some() {
                assert!(ui.get_draft().is_empty());
                ui.set_draft(A_DRAFT.into());
                ui.invoke_change_draft(A_DRAFT.into(), false);
            }
            ui.invoke_open_accounts();
            mock_elapsed_time(Duration::from_millis(35));
            assert!(ui.get_accounts_open());
            let add = ElementHandle::find_by_accessible_label(&ui, "Add account")
                .next()
                .expect("Accounts must expose Add account after the first login");
            assert_eq!(add.accessible_enabled(), Some(true));
            stage.set("waiting for Add to open after the click");
            add.invoke_accessible_default_action();
            crate::wait_for_add_form(&ui).await;
            assert!(ui.get_account_add_open() && ui.get_signed_in());
            assert!(!ui.get_channel_readable());
            assert_eq!(FakeCatalog.index().unwrap().active.as_ref(), Some(&account));

            if let Some(b) = second.as_ref() {
                profile.allow_manual_login(b_handle.clone(), saved(b));
                stage.set("waiting for the confirmed B editor after Add");
                let mut login = b.hold_next_login();
                ui.invoke_login(
                    b.origin.as_str().into(),
                    "fixture".into(),
                    "synthetic-password".into(),
                );
                login.arrived().await;
                assert!(ui.get_account_add_open() && ui.get_account_add_busy());
                assert!(!ui.get_channel_readable());
                assert_eq!(ui.get_server_address().as_str(), server.origin);
                let held = FakeCatalog.index().unwrap();
                assert_eq!(held.active.as_ref(), Some(&account));
                assert_eq!(held.profiles.as_slice(), std::slice::from_ref(&account));
                assert!(FakeCatalog.load(&b_handle).unwrap().is_none());
                ui.invoke_change_draft("edit from the hidden A editor".into(), false);
                login.release();
                let controls = ui.global::<Accounts>();
                while !editor_ready(&ui, &b.origin) || controls.get_busy() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    mock_elapsed_time(Duration::from_millis(35));
                }
                let selected = FakeCatalog.index().unwrap();
                assert_eq!(selected.active.as_ref(), Some(&b_handle));
                assert_eq!(selected.profiles, [account.clone(), b_handle.clone()]);
                assert!(ui.get_draft().is_empty(), "B displayed A's draft");
                ui.set_draft(B_DRAFT.into());
                ui.invoke_change_draft(B_DRAFT.into(), false);

                stage.set("switching from B back to A through Accounts");
                ui.invoke_open_accounts();
                mock_elapsed_time(Duration::from_millis(35));
                assert!(ui.get_accounts_open());
                let row = controls
                    .get_rows()
                    .iter()
                    .find(|row| row.server.as_str() == server.origin)
                    .expect("Accounts has the saved A row");
                assert!(!row.active && row.remembered && row.state == "online");
                let label = format!("{} · @{} · {}", row.label, row.login, row.server);
                account_button(&ui, &label).invoke_accessible_default_action();
                mock_elapsed_time(Duration::from_millis(35));
                let switch = account_button(&ui, "Switch");
                assert_eq!(switch.accessible_enabled(), Some(true));
                switch.invoke_accessible_default_action();
                while !editor_ready(&ui, &server.origin) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    mock_elapsed_time(Duration::from_millis(35));
                }
                assert_eq!(FakeCatalog.index().unwrap().active.as_ref(), Some(&account));
                assert_eq!(ui.get_draft().as_str(), A_DRAFT);
            } else {
                ui.global::<Accounts>().invoke_cancel_add();
                assert!(!ui.get_account_add_open() && ui.get_accounts_open());
            }
            stage.set("saving and stopping the managed workspace");
            let WorkspaceOwner::Managed(dispatch) = ownership.take_for_shutdown().await else {
                panic!("the first account must keep its managed owner");
            };
            assert!(dispatch.stop(ExitMode::Save).await);
            if let Some(b) = second.as_ref() {
                for (handle, server, expected) in
                    [(&account, &server, A_DRAFT), (&b_handle, b, B_DRAFT)]
                {
                    let store = FakeCatalog
                        .open_local_state(handle, &server.origin, SAME_USER)
                        .unwrap()
                        .unwrap();
                    assert_eq!(store.try_draft(SAME_ROOM, None).unwrap(), expected);
                    assert!(store.pending_sends().unwrap().is_empty());
                }
            }
            ui.hide().unwrap();
        })
        .await;
    stage.set("draining the fixture and checking for unexpected posts");
    server.finish_and_assert_posts(&[]).await;
    if let Some(b) = second {
        b.finish_and_assert_posts(&[]).await;
    }
}

fn account_button(ui: &Postroom, label: &str) -> ElementHandle {
    ElementHandle::find_by_accessible_label(ui, label)
        .find(|element| element.accessible_role() == Some(AccessibleRole::Button))
        .unwrap_or_else(|| panic!("missing Accounts button {label}"))
}

#[tokio::test]
async fn first_manual_add_requires_the_current_remembered_generation() {
    use controller::{Command, Controller};

    timeout(WAIT * 4, async {
        for remember in [false, true] {
            let server = Server::start("manual-add-admission-token").await;
            let profile = SharedProfile::new(Vec::new());
            let account = session_handle(1, 1);
            if remember {
                profile.allow_manual_login(account.clone(), saved(&server));
            }
            profile
                .scope(async {
                    let mut controller = Controller::default();
                    controller.command(Command::Login {
                        server: server.origin.clone(),
                        login: "fixture".into(),
                        secret: "synthetic-password".into(),
                    });
                    finish(&mut controller).await;
                    let view = controller.snapshot();
                    assert!(view.signed_in);
                    if remember {
                        assert_eq!(view.resumed_remembered.as_ref(), Some(&account));
                        let mut view = view;
                        view.busy = false;
                        assert!(matches!(
                            startup_handoff_selection(&view, false).await,
                            Ok(Some(_))
                        ));
                        let renewed = session_handle(1, 2);
                        FakeCatalog.forget(&account).unwrap();
                        profile.remember_after_expiry(renewed.clone(), saved(&server));
                        assert!(FakeCatalog.set_active(&renewed).unwrap());
                        assert!(matches!(
                            startup_handoff_selection(&view, false).await,
                            Ok(None)
                        ));
                    } else {
                        assert!(view.resumed_remembered.is_none());
                        assert!(FakeCatalog.index().unwrap().profiles.is_empty());
                    }
                    controller.stop_jobs_for_exit().await;
                })
                .await;
            server.finish_and_assert_posts(&[]).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn cancelled_first_manual_login_rejects_late_success() {
    use controller::{Command, Controller, Job, SignInAttempt};

    let server = Server::start("cancelled-manual-add-token").await;
    let profile = SharedProfile::new(Vec::new());
    profile.allow_manual_login(session_handle(1, 1), saved(&server));
    profile
        .scope(async {
            let client = mm_client::Client::login(&server.origin, "fixture", "synthetic-password")
                .await
                .unwrap();
            let mut controller = Controller::default();
            let epoch = controller.begin_auth("Signing in…");
            controller.first_manual_add = true;
            controller.complete(Job::Auth(
                epoch,
                Err(mm_client::Error::MfaRequired(401u16.try_into().unwrap())),
                None,
                Some(SignInAttempt {
                    server: server.origin.clone(),
                    login: "fixture".into(),
                    secret: "synthetic-password".into(),
                }),
            ));
            assert!(controller.snapshot().mfa_required);
            controller.command(Command::CancelVerification(epoch));
            controller.complete(Job::Auth(epoch, Ok(client), None, None));
            assert!(!controller.snapshot().signed_in);
            assert!(!controller.first_manual_add && controller.writer.is_none());
            assert!(FakeCatalog.index().unwrap().profiles.is_empty());
        })
        .await;
    server.finish_and_assert_posts(&[]).await;
}
