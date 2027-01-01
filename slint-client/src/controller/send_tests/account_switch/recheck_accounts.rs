use super::{
    Event, FakeCatalog, ForegroundPorts, Server, SharedProfile, WAIT, account_dispatch,
    credentials, session_handle, store, visit,
};
use crate::{
    Accounts, ManagedAccounts, ManagedWorkspace, Postroom, apply_managed_event,
    controller::session_binding::Catalog, draft_io::ExitMode, shutdown,
    wire_managed_accounts_recheck, wire_managed_switch,
};
use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
use slint::{ComponentHandle, Model, PhysicalSize};
use std::{cell::RefCell, rc::Rc, time::Duration};

#[test]
fn accounts_recheck_retries_catalog_and_entry_reads_without_publishing_stale_rows() {
    crate::run_add_ui_test(WAIT * 6, async {
        let a = Server::start_named("account-read-retry-a", "alpha").await;
        let b = Server::start_named("account-read-retry-b", "beta").await;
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
                let runtime = tokio::runtime::Handle::current();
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
                wire_managed_accounts_recheck(&ui, &runtime, &dispatch, &workspace, &list);
                let render = |event| {
                    apply_managed_event(
                        &ui,
                        &runtime,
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
                let controls = ui.global::<Accounts>();
                let mut ready = async || {
                    loop {
                        while let Ok(event) = events.try_recv() {
                            render(event);
                        }
                        if !ui.get_busy()
                            && !controls.get_busy()
                            && controls.get_rows().row_count() == 2
                        {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                        mock_elapsed_time(Duration::from_millis(32));
                    }
                };
                ready().await;
                ui.invoke_open_accounts();
                mock_elapsed_time(Duration::from_millis(32));
                assert!(ui.get_accounts_open());
                let begin = || {
                    list.begin_refresh(
                        &ui,
                        &dispatch,
                        workspace.borrow().as_ref().map(|active| &active.foreground),
                    )
                    .unwrap()
                };

                // Hold a successful completion across a newer catalog read failure.
                let (older, rows) = begin().read().await;
                assert!(rows.is_some());
                profile.set_index_available(false);
                let (older_failure, failed_rows) = begin().read().await;
                assert!(failed_rows.is_none());
                let (current, unavailable) = begin().read().await;
                assert!(unavailable.is_none());
                list.publish_refresh(&ui, &dispatch, current, unavailable);
                assert!(controls.get_recheck_available());
                assert_eq!(controls.get_rows().row_count(), 0);
                list.publish_refresh(&ui, &dispatch, older, rows);
                assert!(controls.get_recheck_available());
                assert_eq!(controls.get_rows().row_count(), 0);

                profile.set_index_available(true);
                profile.fail_next_load(b_handle.clone());
                controls.invoke_recheck();
                while !controls.get_recheck_available() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    mock_elapsed_time(Duration::from_millis(32));
                }
                let rows = controls.get_rows();
                assert_eq!(rows.row_count(), 1);
                let neighbor = rows.row_data(0).unwrap();
                assert!(neighbor.active);
                assert_eq!(neighbor.server.as_str(), a.origin);
                assert_eq!(neighbor.label.as_str(), "alpha");
                assert!(controls.get_busy(), "an incomplete pair cannot switch");

                controls.invoke_recheck();
                ready().await;
                assert!(!controls.get_recheck_available());
                // A failed completion from an earlier request cannot erase the recovered pair.
                list.publish_refresh(&ui, &dispatch, older_failure, failed_rows);
                assert!(!controls.get_recheck_available());
                assert_eq!(controls.get_rows().row_count(), 2);
                assert!(dispatch.is_foreground(&a1.activation));
                assert!(dispatch.stop(ExitMode::Save).await);
                assert!(task.await.unwrap().is_none());
                ui.hide().unwrap();
            })
            .await;
        a.finish_and_assert_posts(&[]).await;
        b.finish_and_assert_posts(&[]).await;
    });
}

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered account controls"]
fn accounts_recheck_recovers_an_unavailable_remembered_account() {
    crate::run_add_ui_test(WAIT * 6, async {
        const SAVED: &str = "Draft in stopped account C";
        let a = Server::start_named("account-recheck-a", "alpha").await;
        let c = Server::start_named("account-recheck-c", "gamma").await;
        let (a_handle, c_handle) = (session_handle(1, 1), session_handle(2, 1));
        let profile = SharedProfile::new(vec![
            (a_handle.clone(), credentials(&a)),
            (c_handle.clone(), credentials(&c)),
        ]);
        profile
            .scope(async {
                // The state left by partial Quit: A owns the foreground and C
                // has a remembered session and draft but no running worker.
                store(&c_handle, &c)
                    .set_draft(super::SAME_ROOM, None, SAVED)
                    .unwrap();
                let (dispatch, mut events, task) =
                    account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                        ForegroundPorts::default()
                    });
                let (a1, view) = visit(&dispatch, &mut events, None, &a_handle, &a).await;
                let runtime = tokio::runtime::Handle::current();
                let ui = Postroom::new().unwrap();
                slint::select_bundled_translation("en").unwrap();
                ui.window().set_size(PhysicalSize::new(640, 500));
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
                wire_managed_accounts_recheck(&ui, &runtime, &dispatch, &workspace, &list);
                wire_managed_switch(&ui, dispatch.clone(), workspace.clone(), list.clone());
                let render = |event| {
                    apply_managed_event(
                        &ui,
                        &runtime,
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

                let mut pump = async |ready: &dyn Fn() -> bool| {
                    loop {
                        while let Ok(event) = events.try_recv() {
                            render(event);
                        }
                        mock_elapsed_time(Duration::from_millis(32));
                        if ready() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                };
                let controls = ui.global::<Accounts>();
                let c_row = || {
                    controls
                        .get_rows()
                        .iter()
                        .find(|row| row.server.as_str() == c.origin)
                };
                let button = |label: &str| {
                    ElementHandle::find_by_accessible_label(&ui, label)
                        .find(|item| item.accessible_role() == Some(AccessibleRole::Button))
                        .expect("missing Accounts button")
                };
                let frame = || mock_elapsed_time(Duration::from_millis(32));
                let row_label = || {
                    let row = c_row().unwrap();
                    format!("{} · @{} · {}", row.label, row.login, row.server)
                };
                let select_c = || {
                    let label = row_label();
                    button(&label).invoke_accessible_default_action();
                    frame();
                };

                pump(&|| !controls.get_busy() && c_row().is_some()).await;
                let mut failed_switch = c.hold_next_resume_401();
                ui.invoke_open_accounts();
                frame();
                select_c();
                button("Switch").invoke_accessible_default_action();
                failed_switch.arrived().await;
                let mut failed_refresh = c.hold_next_resume_401();
                failed_switch.release();
                pump(&|| !ui.get_busy()).await;
                failed_refresh.arrived().await;
                failed_refresh.release();
                pump(&|| controls.get_recheck_available()).await;
                assert!(dispatch.is_foreground(&a1.activation));
                assert_eq!(c_row().unwrap().state.as_str(), "unavailable");

                ui.invoke_open_accounts();
                frame();
                select_c();
                assert_eq!(button("Switch").accessible_enabled(), Some(false));
                assert_eq!(button("Try again").accessible_enabled(), Some(true));
                button("Try again").invoke_accessible_default_action();
                pump(&|| !controls.get_busy() && c_row().is_some_and(|row| row.state == "online"))
                    .await;
                assert!(dispatch.is_foreground(&a1.activation));
                select_c();
                assert_eq!(button("Switch").accessible_enabled(), Some(true));
                button("Switch").invoke_accessible_default_action();
                pump(&|| {
                    ui.get_server_address().as_str() == c.origin && ui.get_draft().as_str() == SAVED
                })
                .await;
                assert_eq!(
                    FakeCatalog.index().unwrap().active.as_ref(),
                    Some(&c_handle)
                );

                assert!(dispatch.stop(ExitMode::Save).await);
                assert!(task.await.unwrap().is_none());
                ui.hide().unwrap();
            })
            .await;
        a.finish_and_assert_posts(&[]).await;
        c.finish_and_assert_posts(&[]).await;
    });
}

#[test]
fn active_503_allows_switch_to_verified_neighbor_but_not_revoked_target() {
    crate::run_add_ui_test(WAIT * 6, async {
        const A_TEXT: &str = "A's last accepted edit";
        const B_TEXT: &str = "B's independent saved draft";
        let a = Server::start_named("active-503-a", "same-name").await;
        let b = Server::start_named("active-503-b", "same-name").await;
        let (a_handle, b_handle) = (session_handle(1, 1), session_handle(2, 1));
        let profile = SharedProfile::new(vec![
            (a_handle.clone(), credentials(&a)),
            (b_handle.clone(), credentials(&b)),
        ]);
        profile
            .scope(async {
                store(&b_handle, &b)
                    .set_draft(super::SAME_ROOM, None, B_TEXT)
                    .unwrap();
                let (dispatch, mut events, task) =
                    account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                        ForegroundPorts::default()
                    });
                let (a1, view) = visit(&dispatch, &mut events, None, &a_handle, &a).await;
                let runtime = tokio::runtime::Handle::current();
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
                    apply_managed_event(
                        &ui,
                        &runtime,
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
                let controls = ui.global::<Accounts>();
                let mut pump = async |ready: &dyn Fn() -> bool| {
                    loop {
                        while let Ok(event) = events.try_recv() {
                            render(event);
                        }
                        mock_elapsed_time(Duration::from_millis(32));
                        if ready() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                };
                pump(&|| !controls.get_busy() && controls.get_rows().row_count() == 2).await;
                let row = |origin: &str| {
                    controls
                        .get_rows()
                        .iter()
                        .find(|row| row.server.as_str() == origin)
                        .unwrap()
                };
                let before = FakeCatalog.index().unwrap();
                for revoked in [true, false] {
                    let mut failed_a = a.hold_next_resume_503();
                    let mut check_b = if revoked {
                        b.hold_next_resume_401()
                    } else {
                        b.hold_next_resume()
                    };
                    let refresh = list
                        .begin_refresh(
                            &ui,
                            &dispatch,
                            workspace.borrow().as_ref().map(|active| &active.foreground),
                        )
                        .unwrap();
                    let ((refresh, rows), ()) = tokio::join!(refresh.read(), async {
                        failed_a.arrived().await;
                        check_b.arrived().await;
                        failed_a.release();
                        check_b.release();
                    });
                    list.publish_refresh(&ui, &dispatch, refresh, rows);
                    assert!(row(&a.origin).active);
                    assert_eq!(row(&a.origin).state.as_str(), "unavailable");
                    assert_eq!(
                        row(&b.origin).state.as_str(),
                        if revoked { "unavailable" } else { "online" }
                    );
                    assert_eq!(controls.get_busy(), revoked);
                    if revoked {
                        controls.invoke_switch_account(row(&b.origin).key);
                        assert!(dispatch.is_foreground(&a1.activation));
                        let selected = FakeCatalog.index().unwrap();
                        assert_eq!(selected.active, before.active);
                        assert_eq!(selected.active_revision, before.active_revision);
                    }
                }

                ui.invoke_change_draft(A_TEXT.into(), false);
                let mut fresh_b = b.hold_next_resume();
                controls.invoke_switch_account(row(&b.origin).key);
                fresh_b.arrived().await;
                let selected = FakeCatalog.index().unwrap();
                assert_eq!(selected.active, before.active);
                assert_eq!(selected.active_revision, before.active_revision);
                fresh_b.release();
                pump(&|| {
                    ui.get_server_address().as_str() == b.origin
                        && ui.get_draft().as_str() == B_TEXT
                })
                .await;
                assert!(!dispatch.is_foreground(&a1.activation));
                let after = FakeCatalog.index().unwrap();
                assert_eq!(after.active.as_ref(), Some(&b_handle));
                assert!(after.active_revision > before.active_revision);
                assert!(
                    dispatch.stop(ExitMode::Save).await,
                    "first Quit after the verified Switch to B failed"
                );
                assert!(task.await.unwrap().is_none());
                assert_eq!(
                    store(&a_handle, &a)
                        .try_draft(super::SAME_ROOM, None)
                        .unwrap(),
                    A_TEXT
                );
                assert_eq!(
                    store(&b_handle, &b)
                        .try_draft(super::SAME_ROOM, None)
                        .unwrap(),
                    B_TEXT
                );
                ui.hide().unwrap();
            })
            .await;
        a.finish_and_assert_posts(&[]).await;
        b.finish_and_assert_posts(&[]).await;
    });
}

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered Login controls"]
fn expired_login_waits_for_catalog_and_retries_without_losing_credentials() {
    use crate::{login_form, wire_managed_accounts_recheck};
    use slint::platform::{Key, WindowEvent};
    use tokio::sync::oneshot;

    crate::run_add_ui_test(WAIT * 6, async {
        let a = Server::start("vacant-login-a").await;
        let (original, renewed) = (session_handle(1, 1), session_handle(1, 2));
        let profile = SharedProfile::new(vec![(original.clone(), credentials(&a))]);
        profile.allow_manual_login(
            renewed.clone(),
            local_state::SavedSession {
                login_session: true,
                ..credentials(&a)
            },
        );
        profile
            .scope(async {
                let (dispatch, mut events, task) =
                    account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                        ForegroundPorts::default()
                    });
                let (visit, view) = visit(&dispatch, &mut events, None, &original, &a).await;
                let ui = Postroom::new().unwrap();
                slint::select_bundled_translation("en").unwrap();
                ui.set_server_address(a.origin.clone().into());
                ui.window().set_size(PhysicalSize::new(640, 500));
                ui.show().unwrap();
                ui.window()
                    .dispatch_event(WindowEvent::WindowActiveChanged(true));
                let runtime = tokio::runtime::Handle::current();
                let list = Rc::new(ManagedAccounts::default());
                let workspace = Rc::new(RefCell::new(None::<ManagedWorkspace>));
                let shutdown = shutdown::Shutdown::default();
                #[cfg(target_os = "macos")]
                let file_drop = crate::media::FileDrop::new(
                    &ui,
                    &crate::Ui::default(),
                    &tokio::sync::mpsc::unbounded_channel().0,
                    &visit.ports.navigation,
                );
                login_form::wire_managed(&ui, &runtime, dispatch.clone(), list.login.clone());
                wire_managed_accounts_recheck(&ui, &runtime, &dispatch, &workspace, &list);
                let render = |event| {
                    apply_managed_event(
                        &ui,
                        &runtime,
                        &dispatch,
                        &mut workspace.borrow_mut(),
                        &shutdown,
                        &list,
                        event,
                        #[cfg(target_os = "macos")]
                        &file_drop,
                    );
                };
                let epoch = view.epoch;
                render(Event::Foreground(Some(visit.clone())));
                render(Event::Snapshot(visit.activation.clone(), view));
                let mut expiry = a.hold_next_directory_401();
                assert!(dispatch.foreground(&visit.activation, super::Command::Refresh(epoch)));
                expiry.arrived().await;
                expiry.release();
                let vacant = loop {
                    let event = events.recv().await.unwrap();
                    if matches!(event, Event::Foreground(None)) {
                        break event;
                    }
                    render(event);
                };
                let (release, held) = oneshot::channel();
                let held = RefCell::new(Some(held));
                list.refresh_gate.replace(Some(Box::new(move |refresh| {
                    if refresh.activation.is_none() {
                        held.borrow_mut().take()
                    } else {
                        None
                    }
                })));
                render(vacant);
                assert!(!ui.get_signed_in());
                let frame = || mock_elapsed_time(Duration::from_millis(32));
                let press = |key: Key| {
                    ui.window()
                        .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
                    ui.window()
                        .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
                    frame();
                };
                let type_text = |text: &str| {
                    for character in text.chars() {
                        ui.window().dispatch_event(WindowEvent::KeyPressed {
                            text: character.to_string().into(),
                        });
                    }
                    frame();
                };
                let find_button = |label| {
                    ElementHandle::find_by_accessible_label(&ui, label)
                        .find(|element| element.accessible_role() == Some(AccessibleRole::Button))
                };
                let button = |label| find_button(label).expect("Login control is rendered");
                frame();
                press(Key::Return); // Server address → username.
                type_text("fixture");
                press(Key::Return); // Username → password.
                type_text("synthetic-password");
                let mut login = a.hold_next_login();
                assert_eq!(button("Sign in").accessible_enabled(), Some(false));
                button("Sign in").invoke_accessible_default_action();
                press(Key::Return);
                assert!(!list.login.borrow().has_attempt());

                profile.set_index_available(false);
                release.send(()).unwrap();
                while find_button("Retry saved sign-ins").is_none() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    frame();
                }
                assert_eq!(button("Sign in").accessible_enabled(), Some(false));
                assert_eq!(
                    button("Retry saved sign-ins").accessible_enabled(),
                    Some(true)
                );
                assert!(!list.login.borrow().has_attempt());
                profile.set_index_available(true);
                button("Retry saved sign-ins").invoke_accessible_default_action();
                while button("Sign in").accessible_enabled() != Some(true) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    frame();
                }
                assert_eq!(button("Sign in").accessible_enabled(), Some(true));
                button("Sign in").invoke_accessible_default_action();
                login.arrived().await;
                login.release();
                while !ui.get_signed_in()
                    || FakeCatalog.index().unwrap().active.as_ref() != Some(&renewed)
                {
                    while let Ok(event) = events.try_recv() {
                        render(event);
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    frame();
                }
                assert!(dispatch.stop(ExitMode::Save).await);
                assert!(task.await.unwrap().is_none());
                ui.hide().unwrap();
            })
            .await;
        a.finish_and_assert_posts(&[]).await;
    });
}
