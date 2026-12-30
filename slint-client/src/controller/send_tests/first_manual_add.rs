use super::{SAME_ROOM, SAME_USER, Server, WAIT};
use crate::{
    Accounts, Postroom, ReaderRoute, Snapshot, Ui, WorkspaceOwner, WorkspaceOwnership,
    controller::{self, runtime::ForegroundPorts, session_binding::Catalog},
    draft_io::ExitMode,
    login_form, render, shutdown, startup_handoff_selection, verify_workspace_handoff,
    wait_for_startup_handoff, watch_startup_handoff_ui,
};
use i_slint_backend_testing::{ElementHandle, mock_elapsed_time};
use local_state::SavedSession;
use slint::{ComponentHandle, PhysicalSize};
use std::{rc::Rc, sync::Arc, time::Duration};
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
        let result = timeout(WAIT * 4, exercise(handle)).await;
        slint::quit_event_loop().unwrap();
        result.expect("first manual login did not reach Add");
    })
    .unwrap();
    slint::run_event_loop_until_quit().unwrap();
}

async fn exercise(runtime: tokio::runtime::Handle) {
    let server = Server::start("first-manual-add-token").await;
    let account = session_handle(1, 1);
    let profile = SharedProfile::new(Vec::new());
    profile.allow_manual_login(account.clone(), saved(&server));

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
            login.arrived().await;
            login.release();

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
            while !ui.get_signed_in() || ui.get_busy() || !ui.global::<Accounts>().get_can_add() {
                tokio::time::sleep(Duration::from_millis(10)).await;
                mock_elapsed_time(Duration::from_millis(35));
            }
            ui.invoke_open_accounts();
            mock_elapsed_time(Duration::from_millis(35));
            assert!(ui.get_accounts_open());
            let add = ElementHandle::find_by_accessible_label(&ui, "Add account")
                .next()
                .expect("Accounts must expose Add account after the first login");
            assert_eq!(add.accessible_enabled(), Some(true));
            add.invoke_accessible_default_action();
            assert!(ui.get_account_add_open() && ui.get_signed_in());
            assert!(!ui.get_channel_readable());
            assert_eq!(FakeCatalog.index().unwrap().active.as_ref(), Some(&account));

            ui.global::<Accounts>().invoke_cancel_add();
            assert!(!ui.get_account_add_open() && ui.get_accounts_open());
            let WorkspaceOwner::Managed(dispatch) = ownership.take_for_shutdown().await else {
                panic!("the first account must keep its managed owner");
            };
            assert!(dispatch.stop(ExitMode::Save).await);
            ui.hide().unwrap();
        })
        .await;
    server.finish_and_assert_posts(&[]).await;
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
                    // Stopping the signed-in controller can cancel an idle
                    // connection before it writes any HTTP request bytes.
                    server.begin_quit_drain();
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
