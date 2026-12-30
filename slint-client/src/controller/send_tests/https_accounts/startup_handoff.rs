use super::*;
use crate::{
    Accounts, Postroom, ReaderRoute, StartupAdmission, Ui, WorkspaceOwner, WorkspaceOwnership,
    controller, login_form, render, shutdown, startup_handoff_ready, verify_workspace_handoff,
    wait_for_startup_handoff, watch_startup_handoff_ui,
};
use i_slint_backend_testing::{init_integration_test_with_mock_time, mock_elapsed_time};
use slint::{ComponentHandle, PhysicalSize};
use std::{rc::Rc, sync::Arc, time::Duration};

#[test]
#[ignore = "starts an isolated loopback TLS fixture and a headless window"]
fn ordinary_numeric_https_resume_transfers_to_add() {
    let Some(trust) = std::env::var_os("POSTROOM_TEST_TLS_TRUST") else {
        run_https_fixture("startup-handoff");
        return;
    };
    assert_eq!(trust.to_str(), Some("trusted"));
    let server = std::env::var("POSTROOM_TEST_HTTPS_INSTALLATION").unwrap();
    let address = Client::browser_workspace(&server).unwrap();
    assert_eq!(address.as_str(), server);
    assert_eq!(address.scheme(), "https");
    assert_eq!(address.host_str(), Some("127.0.0.1"));
    assert!(address.port().is_some_and(|port| port >= 1024));
    assert_eq!(address.path(), "/mattermost");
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
        let result = timeout(WAIT * 4, exercise(&handle, &server)).await;
        slint::quit_event_loop().unwrap();
        result.expect("ordinary HTTPS Resume did not reach Add");
    })
    .unwrap();
    slint::run_event_loop_until_quit().unwrap();
}

async fn exercise(runtime: &tokio::runtime::Handle, server: &str) {
    const DRAFT: &str = "last accepted HTTPS draft before owner transfer";
    let account = session_handle(1, 1);
    let profile = SharedProfile::new(vec![(
        account.clone(),
        SavedSession {
            server: server.into(),
            user_id: "a".into(),
            token: "fixture-a".into(),
            login_session: false,
        },
    )]);
    profile
        .scope(async {
            assert!(FakeCatalog.set_active(&account).unwrap());
            let index = FakeCatalog.index().unwrap();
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
            assert!(commands.send(Command::Resume).is_ok());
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
            assert_eq!(view.resumed_remembered.as_ref(), Some(&account));
            let epoch = view.epoch;
            render(&ui, &state, &ports.navigation, &ports.visibility, view);
            mock_elapsed_time(Duration::from_millis(32));

            // This is the ordinary startup admission branch. It rechecks the
            // remembered catalog and keeps the exact selection for the transfer.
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

            let editor_ready = || {
                ui.get_signed_in()
                    && !ui.get_busy()
                    && ui.get_server_address().as_str() == server
                    && ui.get_account_label().as_str() == "alice"
                    && ui.get_selected_room().as_str() == ROOM
                    && ui.get_channel_readable()
                    && !crate::retained_drafts::editor_writing(&ui, false)
            };
            while !editor_ready() {
                tokio::time::sleep(Duration::from_millis(5)).await;
                mock_elapsed_time(Duration::from_millis(32));
            }
            ui.set_draft(DRAFT.into());
            ui.invoke_change_draft(DRAFT.into(), false);
            let editor = Destination {
                room: ROOM.into(),
                root: None,
            };
            assert_eq!(state.lock().unwrap().pending[&editor].text, DRAFT);
            #[cfg(target_os = "macos")]
            let file_drop = crate::media::FileDrop::new(&ui, &state, &commands, &ports.navigation);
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
            while !controls.get_can_add() || !editor_ready() {
                tokio::time::sleep(Duration::from_millis(5)).await;
                mock_elapsed_time(Duration::from_millis(32));
            }
            assert_eq!(ui.get_selected_room().as_str(), ROOM);
            assert_eq!(ui.get_draft().as_str(), DRAFT);
            ui.invoke_open_accounts();
            assert!(ui.get_accounts_open());
            controls.invoke_add_account();
            crate::wait_for_add_form(&ui).await;
            assert!(!ui.get_channel_readable());
            controls.invoke_cancel_add();
            assert!(!ui.get_account_add_open() && ui.get_accounts_open());
            let current = FakeCatalog.index().unwrap();
            assert_eq!(current.active, index.active);
            assert_eq!(current.active_revision, index.active_revision);
            assert_eq!(current.profiles, [account.clone()]);

            let WorkspaceOwner::Managed(dispatch) = owner.take_for_shutdown().await else {
                panic!("ordinary HTTPS Resume lost its managed writer");
            };
            assert!(dispatch.check_drafts().await);
            let open = || {
                FakeCatalog
                    .open_local_state(&account, server, "a")
                    .unwrap()
                    .unwrap()
            };
            assert_eq!(open().try_draft(ROOM, None).unwrap(), DRAFT);
            assert!(open().pending_sends().unwrap().is_empty());
            assert!(dispatch.stop(ExitMode::Save).await);
            assert_eq!(open().try_draft(ROOM, None).unwrap(), DRAFT);
            ui.hide().unwrap();
        })
        .await;
}
