#[path = "add_installation.rs"]
mod add_installation;
#[path = "quit_retry.rs"]
mod quit_retry;
#[path = "reauth.rs"]
mod reauth;
#[path = "recheck_accounts.rs"]
mod recheck_accounts;
#[path = "reconnect_accounts.rs"]
mod reconnect_accounts;
#[path = "rendered_workflow.rs"]
mod rendered_workflow;
#[path = "same_installation_ack.rs"]
mod same_installation_ack;
#[path = "stale_vacant_login.rs"]
mod stale_vacant_login;
#[path = "system_quit_401.rs"]
mod system_quit_401;
#[path = "system_quit_writer_lock.rs"]
mod system_quit_writer_lock;
#[path = "writer_lock.rs"]
mod writer_lock;

use super::{A_NEWER, B_DRAFT, ORIGINAL, SAME_ROOM, SAME_USER, Server, WAIT, assert_drafts};
use crate::{
    account_dispatch::{self, Event, Foreground, Handle, ManualSignIn, Selection},
    controller::{
        Command, Controller, Snapshot,
        manual_auth::{ManualAuth, Outcome},
        runtime::ForegroundPorts,
        session_binding::Catalog,
    },
    draft_io::ExitMode,
    workspace::{Destination, Draft},
};
use local_state::{LocalState, PendingSend, SavedSession, SessionHandle};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{mpsc, oneshot},
    time::timeout,
};

use super::super::{
    Client,
    credentials::{CALLS, FakeCatalog, SharedProfile},
    finish, session_handle,
};

fn credentials(server: &Server) -> SavedSession {
    SavedSession {
        server: server.origin.clone(),
        user_id: SAME_USER.into(),
        token: server.token.into(),
        login_session: false,
    }
}

fn store(account: &SessionHandle, server: &Server) -> LocalState {
    FakeCatalog
        .open_local_state(account, &server.origin, SAME_USER)
        .unwrap()
        .unwrap()
}

fn room() -> Destination {
    Destination {
        room: SAME_ROOM.into(),
        root: None,
    }
}

fn edit(view: &Snapshot, text: &str) -> Draft {
    Draft {
        edit: view.draft.edit + 1,
        text: text.into(),
    }
}

async fn event(events: &mut mpsc::UnboundedReceiver<Event>) -> Event {
    let event = timeout(WAIT, events.recv())
        .await
        .expect("dispatcher event timed out")
        .expect("dispatcher closed unexpectedly");
    if let Event::Failed(error) = &event {
        panic!("account switch failed: {error}");
    }
    event
}

async fn visit(
    dispatch: &Handle,
    events: &mut mpsc::UnboundedReceiver<Event>,
    previous: Option<&Foreground>,
    target: &SessionHandle,
    server: &Server,
) -> (Foreground, Arc<Snapshot>) {
    let index = FakeCatalog.index().unwrap();
    assert_eq!(index.active.as_ref(), previous.map(|visit| &visit.handle));
    assert!(
        dispatch
            .switch(Selection {
                target: target.clone(),
                expected: index.active,
                revision: index.active_revision,
                foreground: previous.map(|visit| visit.activation.clone()),
            })
            .is_some()
    );

    let foreground = loop {
        if let Event::Foreground(Some(active)) = event(events).await {
            assert_eq!(&active.handle, target);
            break active;
        }
    };
    if let Some(previous) = previous {
        assert_ne!(previous.activation, foreground.activation);
        assert!(!dispatch.is_foreground(&previous.activation));
        assert!(previous.ports.slot.lock().unwrap().is_none());
        assert!(!Arc::ptr_eq(&previous.ports.slot, &foreground.ports.slot));
    }
    assert!(dispatch.is_foreground(&foreground.activation));
    let committed = FakeCatalog.index().unwrap();
    assert_eq!(committed.active.as_ref(), Some(target));
    assert_eq!(committed.active_revision, index.active_revision + 1);
    let snapshot = snapshot(events, &foreground, |view| {
        view.server == server.origin && view.selection.room.as_deref() == Some(SAME_ROOM)
    })
    .await;
    assert!(
        foreground
            .ports
            .slot
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|(client, epoch)| {
                client.server() == server.origin && *epoch == snapshot.epoch
            })
    );
    (foreground, snapshot)
}

async fn snapshot(
    events: &mut mpsc::UnboundedReceiver<Event>,
    foreground: &Foreground,
    ready: impl Fn(&Snapshot) -> bool,
) -> Arc<Snapshot> {
    timeout(WAIT, async {
        loop {
            match event(events).await {
                Event::Snapshot(activation, view) if activation == foreground.activation => {
                    assert!(view.signed_in, "foreground visit lost its session");
                    if ready(&view) {
                        break view;
                    }
                }
                Event::Foreground(_) | Event::SessionOnly(_) => {
                    panic!("foreground changed before the expected snapshot")
                }
                _ => {}
            }
        }
    })
    .await
    .expect("expected account snapshot timed out")
}

#[tokio::test]
async fn delayed_ack_after_a_b_a_preserves_the_newer_draft() {
    exercise_switch(LateResponse::Ack).await;
}

#[tokio::test]
async fn background_401_retires_only_a_before_a_b_a_returns() {
    exercise_switch(LateResponse::Unauthorized).await;
}

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered account controls"]
fn reconnect_local_callback_keeps_queued_edit_with_its_original_activation() {
    use crate::{ManagedWorkspace, Postroom};
    use slint::ComponentHandle;
    use std::sync::atomic::AtomicBool;

    crate::run_add_ui_test(WAIT * 4, async {
        let a = Server::start("reconnect-callback-a").await;
        let b = Server::start("reconnect-callback-b").await;
        let a_handle = session_handle(1, 1);
        let b_handle = session_handle(2, 1);
        let profile = SharedProfile::new(vec![
            (a_handle.clone(), credentials(&a)),
            (b_handle.clone(), credentials(&b)),
        ]);
        profile
            .scope(async {
                const A_LAST: &str = "A entered this during reconnect";
                store(&a_handle, &a)
                    .set_draft(SAME_ROOM, None, ORIGINAL)
                    .unwrap();
                store(&b_handle, &b)
                    .set_draft(SAME_ROOM, None, B_DRAFT)
                    .unwrap();
                let (dispatch, mut events, task) =
                    account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                        ForegroundPorts::default()
                    });
                let (a1, shown) = visit(&dispatch, &mut events, None, &a_handle, &a).await;
                let ui = Postroom::new().unwrap();
                ui.show().unwrap();
                let runtime = tokio::runtime::Handle::current();
                #[cfg(target_os = "macos")]
                let file_drop = crate::media::FileDrop::new(
                    &ui,
                    &crate::Ui::default(),
                    &mpsc::unbounded_channel().0,
                    &a1.ports.navigation,
                );
                let active = ManagedWorkspace::attach(
                    &ui,
                    &runtime,
                    &dispatch,
                    a1.clone().into(),
                    Arc::new(AtomicBool::new(false)),
                    #[cfg(target_os = "macos")]
                    &file_drop,
                )
                .unwrap();
                active.render(&ui, &dispatch, &a1.activation, shown.clone());
                active.render(
                    &ui,
                    &dispatch,
                    &a1.activation,
                    Arc::new(Snapshot {
                        epoch: shown.epoch,
                        intent: shown.intent,
                        membership_revision: shown.membership_revision,
                        signed_in: true,
                        workspace_withheld: true,
                        local_editor: Some((room(), shown.draft.clone())),
                        ..Snapshot::default()
                    }),
                );
                assert_eq!(ui.get_local_draft().as_str(), ORIGINAL);
                ui.invoke_change_local_draft(A_LAST.into());
                let stale = {
                    let mut state = active.state.lock().unwrap();
                    let accepted = state.pending[&room()].clone();
                    assert_eq!(accepted.text, A_LAST);
                    assert!(state.forward_pending_edits(&dispatch, &a1.activation));
                    Draft {
                        text: "obsolete A callback".into(),
                        edit: accepted.edit + 1,
                    }
                };
                let (b1, shown_b) = visit(&dispatch, &mut events, Some(&a1), &b_handle, &b).await;
                crate::retire_workspace(&ui, &active.state, &a1.ports);
                let active_b = ManagedWorkspace::attach(
                    &ui,
                    &runtime,
                    &dispatch,
                    b1.clone().into(),
                    Arc::new(AtomicBool::new(false)),
                    #[cfg(target_os = "macos")]
                    &file_drop,
                )
                .unwrap();
                active_b.render(&ui, &dispatch, &b1.activation, shown_b);
                assert_eq!(ui.get_draft().as_str(), B_DRAFT);
                ui.invoke_change_local_draft("late at B's normal editor".into());
                assert!(active_b.state.lock().unwrap().pending.is_empty());
                assert!(!dispatch.foreground(
                    &a1.activation,
                    Command::Edit(shown.epoch, room(), stale.clone())
                ));

                let (a2, shown_a2) = visit(&dispatch, &mut events, Some(&b1), &a_handle, &a).await;
                assert_ne!(a1.activation, a2.activation);
                assert_eq!(shown_a2.draft.text, A_LAST);
                assert!(
                    !dispatch.foreground(&a1.activation, Command::Edit(shown.epoch, room(), stale))
                );
                assert!(dispatch.check_drafts().await);
                assert_eq!(
                    store(&a_handle, &a).try_draft(SAME_ROOM, None).unwrap(),
                    A_LAST
                );
                assert_eq!(
                    store(&b_handle, &b).try_draft(SAME_ROOM, None).unwrap(),
                    B_DRAFT
                );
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
fn isolated_add_button_and_cancel_keep_the_confirmed_source() {
    use crate::{Accounts, ManagedAccounts, ManagedWorkspace, Postroom, UiState, login_form};
    use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
    use slint::{ComponentHandle, PhysicalSize};
    use std::{
        cell::RefCell,
        rc::Rc,
        sync::{Mutex, atomic::Ordering},
    };

    crate::run_add_ui_test(WAIT * 3, async {
        let a = Server::start("verified-add-a-token").await;
        let a_handle = session_handle(1, 1);
        let profile = SharedProfile::new(vec![(a_handle.clone(), credentials(&a))]);
        profile
            .scope(async {
                let (dispatch, mut events, task) =
                    account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                        ForegroundPorts::default()
                    });
                let (a1, view) = visit(&dispatch, &mut events, None, &a_handle, &a).await;
                let ui = Postroom::new().unwrap();
                slint::select_bundled_translation("en").unwrap();
                ui.window().set_size(PhysicalSize::new(640, 500));
                ui.show().unwrap();
                assert!(!ui.global::<Accounts>().get_can_add());

                let list = Rc::new(ManagedAccounts::default());
                let gate = list.login.borrow().add_gate();
                let state = Arc::new(Mutex::new(UiState {
                    adding_account: gate.clone(),
                    ..Default::default()
                }));
                let active = ManagedWorkspace {
                    foreground: a1.clone().into(),
                    state: state.clone(),
                };
                let pending = edit(&view, A_NEWER);
                active.render(&ui, &dispatch, &a1.activation, view);
                // Keep the final edit queued in the UI for the Add callback to forward.
                state.lock().unwrap().pending.insert(room(), pending);
                let workspace = Rc::new(RefCell::new(Some(active)));
                let refresh = list
                    .begin_refresh(
                        &ui,
                        &dispatch,
                        Some(&workspace.borrow().as_ref().unwrap().foreground),
                    )
                    .unwrap();
                let (refresh, verified) = profile.spawn(refresh.read()).await.unwrap();
                list.publish_refresh(&ui, &dispatch, refresh, verified);

                login_form::wire_managed(
                    &ui,
                    &tokio::runtime::Handle::current(),
                    dispatch.clone(),
                    list.login.clone(),
                );
                crate::wire_managed_add(
                    &ui,
                    &tokio::runtime::Handle::current(),
                    dispatch.clone(),
                    workspace,
                    list.clone(),
                );
                let action = |name| {
                    mock_elapsed_time(Duration::from_millis(35));
                    ElementHandle::find_by_accessible_label(&ui, name)
                        .find(|element| element.accessible_role() == Some(AccessibleRole::Button))
                        .unwrap_or_else(|| panic!("missing account action {name}"))
                };
                // Let the initial signed-in transition settle before opening a popup.
                mock_elapsed_time(Duration::from_millis(35));
                assert!(
                    ui.global::<Accounts>().get_can_add(),
                    "A did not publish an Add offer"
                );
                ui.invoke_open_accounts();
                assert!(ui.get_accounts_open(), "Accounts did not open for A");
                let add = action("Add account");
                assert_eq!(add.accessible_enabled(), Some(true));
                assert_eq!(ui.get_server_address().as_str(), a.origin);
                add.invoke_accessible_default_action();
                crate::wait_for_add_form(&ui).await;
                assert!(ui.get_account_add_open());
                assert!(gate.load(Ordering::Acquire));
                assert!(!ui.get_channel_readable());
                assert!(!ui.get_notification_thread_readable());
                assert!(
                    state
                        .lock()
                        .unwrap()
                        .edit("hidden input".into(), false)
                        .is_none()
                );
                ui.invoke_login(
                    "http://localhost:9".into(),
                    "fixture".into(),
                    "synthetic-password".into(),
                );
                assert!(!list.login.borrow().has_attempt());
                assert!(!ui.get_account_add_error().is_empty());
                action("Back to accounts").invoke_accessible_default_action();

                assert!(!ui.get_account_add_open());
                assert!(ui.get_accounts_open());
                assert!(!gate.load(Ordering::Acquire));
                assert!(dispatch.is_foreground(&a1.activation));
                assert_eq!(
                    FakeCatalog.index().unwrap().active.as_ref(),
                    Some(&a_handle)
                );
                assert_eq!(ui.get_draft().as_str(), A_NEWER);
                assert!(dispatch.check_drafts().await);
                assert_eq!(
                    store(&a_handle, &a).try_draft(SAME_ROOM, None).unwrap(),
                    A_NEWER
                );
                assert!(dispatch.stop(ExitMode::Save).await);
                assert!(task.await.unwrap().is_none());
                ui.hide().unwrap();
            })
            .await;
        a.finish_and_assert_posts(&[]).await;
    });
}

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for the rendered account form"]
fn isolated_add_form_opens_b_and_keeps_source_draft() {
    exercise_isolated_add_form(&[
        (false, false, false),
        (true, false, false),
        (true, true, false),
    ]);
}

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for the rendered quit dialog"]
fn catalog_failure_allows_retry_but_not_discarding_a_draft() {
    exercise_isolated_add_form(&[(true, false, true)]);
}

fn exercise_isolated_add_form(cases: &'static [(bool, bool, bool)]) {
    const REPLACEMENT: &str = "newer-synthetic-token";
    use crate::{
        Accounts, ManagedAccounts, ManagedWorkspace, Postroom, apply_managed_event, login_form,
        shutdown, wire_managed_switch,
    };
    use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
    use slint::{
        ComponentHandle, PhysicalSize,
        platform::{Key, WindowEvent},
    };
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
    };

    // The form's sign-in task needs Slint's event queue and a separately
    // driven Tokio runtime for the loopback requests and controller workers.
    if !crate::slint_event_loop_test::enter() {
        return;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    let handle = runtime.handle().clone();
    let completed = Rc::new(Cell::new(false));
    let finished = completed.clone();
    slint::spawn_local(async move {
        let exercise = async |cancel_during_detach: bool, replace_b: bool, select_b_on_retry: bool| timeout(WAIT * 6, async {
            let a = Server::start("add-form-a-token").await;
            let b = Server::start("add-form-b-token").await;
            let (a_handle, b_handle) = (session_handle(1, 1), session_handle(2, 1));
            let profile = SharedProfile::new(vec![(a_handle.clone(), credentials(&a))]);
            profile.allow_manual_login(
                b_handle.clone(),
                SavedSession {
                    login_session: true,
                    ..credentials(&b)
                },
            );
            profile
                .scope(async {
                    let ports = ForegroundPorts::default();
                    let detach = cancel_during_detach.then(|| {
                        let (arrived, reached) = oneshot::channel();
                        let (release, wait) = oneshot::channel();
                        ports.deactivate_barrier.lock().unwrap().replace((arrived, wait));
                        (reached, release)
                    });
                    let mut initial_ports = Some(ports);
                    let (dispatch, mut events, task) =
                        account_dispatch::spawn(account_dispatch::verify_remembered, move |_| {
                            initial_ports.take().unwrap_or_default()
                        });
                    let (a1, view) = visit(&dispatch, &mut events, None, &a_handle, &a).await;

                    let ui = Postroom::new().unwrap();
                    slint::select_bundled_translation("en").unwrap();
                    ui.window().set_size(PhysicalSize::new(640, 500));
                    ui.show().unwrap();
                    ui.window()
                        .dispatch_event(WindowEvent::WindowActiveChanged(true));
                    let list = Rc::new(ManagedAccounts::default());
                    let shutdown = shutdown::Shutdown::default();
                    #[cfg(target_os = "macos")]
                    let file_drop = crate::media::FileDrop::new(
                        &ui,
                        &crate::Ui::default(),
                        &mpsc::unbounded_channel().0,
                        &a1.ports.navigation,
                    );
                    let active = ManagedWorkspace::attach(
                        &ui,
                        &handle,
                        &dispatch,
                        a1.clone().into(),
                        list.login.borrow().add_gate(),
                        #[cfg(target_os = "macos")]
                        &file_drop,
                    )
                    .unwrap();
                    active.render(&ui, &dispatch, &a1.activation, view);
                    let before_mfa = "A latest edit before rejecting MFA";
                    ui.invoke_change_draft(before_mfa.into(), false);
                    let refresh = list
                        .begin_refresh(&ui, &dispatch, Some(&active.foreground))
                        .unwrap();
                    let (refresh, verified) = profile.spawn(refresh.read()).await.unwrap();
                    list.publish_refresh(&ui, &dispatch, refresh, verified);
                    let workspace = Rc::new(RefCell::new(Some(active)));
                    login_form::wire_managed(&ui, &handle, dispatch.clone(), list.login.clone());
                    crate::wire_managed_add(&ui, &handle, dispatch.clone(), workspace.clone(), list.clone());
                    wire_managed_switch(&ui, dispatch.clone(), workspace.clone(), list.clone());

                    // Rendering A schedules the signed-in handler on the first frame.
                    mock_elapsed_time(Duration::from_millis(35));
                    assert!(
                        ui.global::<Accounts>().get_can_add(),
                        "A did not publish an Add offer"
                    );
                    ui.invoke_open_accounts();
                    mock_elapsed_time(Duration::from_millis(35));
                    assert!(ui.get_accounts_open(), "Accounts did not open for A");
                    let add = ElementHandle::find_by_accessible_label(&ui, "Add account")
                        .find(|element| element.accessible_role() == Some(AccessibleRole::Button))
                        .expect("Accounts has no Add button");
                    assert_eq!(add.accessible_enabled(), Some(true));
                    add.invoke_accessible_default_action();
                    crate::wait_for_add_form(&ui).await;
                    assert!(ui.get_account_add_open());
                    assert!(!ui.get_channel_readable());
                    mock_elapsed_time(Duration::from_millis(35));
                    let press = |key: &str| {
                        ui.window()
                            .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
                        ui.window()
                            .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
                        mock_elapsed_time(Duration::from_millis(32));
                    };
                    let focused_label = || {
                        i_slint_core::window::WindowInner::from_pub(ui.window())
                            .focus_item.borrow().upgrade().and_then(|item| {
                                item.accessible_string_property(
                                    i_slint_core::accessibility::AccessibleStringProperty::Label,
                                )
                            })
                    };
                    let cancel_from_back = || {
                        for _ in 0..24 {
                            if focused_label().as_deref() == Some("Back to accounts") {
                                break;
                            }
                            let tab: slint::SharedString = Key::Tab.into();
                            press(tab.as_str());
                        }
                        assert_eq!(focused_label().as_deref(), Some("Back to accounts"));
                        press("\n");
                    };
                    let mfa_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let mfa_origin = format!("http://{}/", mfa_listener.local_addr().unwrap());
                    let mfa = handle.spawn(async move {
                        for code in [None, Some("012345")] {
                            let (mut socket, _) = mfa_listener.accept().await.unwrap();
                            let (headers, body) = super::super::request_with_headers(&mut socket).await;
                            assert!(headers.starts_with("POST /api/v4/users/login "));
                            let mut expected = serde_json::json!({
                                "login_id": "fixture",
                                "password": "synthetic-password"
                            });
                            if let Some(code) = code {
                                expected["token"] = serde_json::json!(code);
                            }
                            assert_eq!(serde_json::from_str::<serde_json::Value>(&body).unwrap(), expected);
                            super::response(socket, "401 Unauthorized", "",
                                serde_json::json!({"id": "mfa.validate_token.authenticate.app_error"})).await;
                        }
                    });
                    for text in [mfa_origin.as_str(), "fixture", "synthetic-password"] {
                        press(text);
                        press("\n");
                    }
                    while !ui.get_account_add_mfa_required() || ui.get_account_add_busy() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        mock_elapsed_time(Duration::from_millis(32));
                    }
                    press("012345");
                    press("\n");
                    mfa.await.unwrap();
                    while ui.get_account_add_busy() || ui.get_account_add_error().is_empty() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        mock_elapsed_time(Duration::from_millis(32));
                    }
                    assert!(ui.get_account_add_mfa_required());
                    assert_eq!(focused_label().as_deref(), Some("Verification code"));
                    cancel_from_back();
                    assert!(ui.get_accounts_open());
                    assert!(!ui.get_account_add_open());
                    assert!(!ui.get_account_add_mfa_required());
                    assert!(ui.get_account_add_error().is_empty());
                    assert_eq!(focused_label().as_deref(), Some("Add account"));
                    assert!(dispatch.is_foreground(&a1.activation));
                    assert_eq!(FakeCatalog.index().unwrap().profiles.as_slice(), std::slice::from_ref(&a_handle));

                    let saved = store(&a_handle, &a);
                    while saved.try_draft(SAME_ROOM, None).unwrap() != before_mfa {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    assert!(dispatch.check_drafts().await);
                    assert_eq!(saved.try_draft(SAME_ROOM, None).unwrap(), before_mfa);

                    // The next successful Add must flush the newer, UI-only edit.
                    assert!(workspace.borrow().as_ref().unwrap().state.lock().unwrap()
                        .edit(A_NEWER.into(), false).is_some());
                    press("\n");
                    crate::wait_for_add_form(&ui).await;
                    assert!(ui.get_account_add_open());
                    assert_eq!(focused_label().as_deref(), Some("Server address"));
                    let mut login = b.hold_next_login();
                    for text in [b.origin.as_str(), "fixture", "synthetic-password"] {
                        press(text);
                        press("\n");
                    }
                    assert!(
                        ui.get_account_add_busy(),
                        "the form did not submit the sign-in"
                    );
                    login.arrived().await;
                    assert!(ui.get_account_add_open());
                    assert!(dispatch.is_foreground(&a1.activation));
                    assert_eq!(
                        FakeCatalog.index().unwrap().active.as_ref(),
                        Some(&a_handle)
                    );
                    login.release();

                    let wait_for_workspace =
                        async |events: &mut mpsc::UnboundedReceiver<Event>, server: &Server| {
                            loop {
                                let event = timeout(WAIT, events.recv()).await.unwrap().unwrap();
                                if let Event::Failed(error) = &event {
                                    assert!(select_b_on_retry, "account switch failed: {error}");
                                    assert!(
                                        error == &local_state::Error::CredentialStoreAccessFailed.to_string()
                                            || error == "Couldn’t remove the cancelled sign-in credentials.",
                                        "unexpected rollback error: {error}",
                                    );
                                }
                                let ready = matches!(&event, Event::Snapshot(activation, view)
                                    if dispatch.is_foreground(activation)
                                    && view.server == server.origin && view.signed_in && !view.busy
                                    && view.selection.room.as_deref() == Some(SAME_ROOM));
                                apply_managed_event(
                                    &ui,
                                    &handle,
                                    &dispatch,
                                    &mut workspace.borrow_mut(),
                                    &shutdown,
                                    &list,
                                    event,
                                    #[cfg(target_os = "macos")]
                                    &file_drop,
                                );
                                if ready {
                                    let workspace = workspace.borrow();
                                    break workspace
                                        .as_ref()
                                        .unwrap()
                                        .foreground
                                        .activation
                                        .clone();
                                }
                            }
                        };
                    if let Some((reached, release)) = detach {
                        reached.await.unwrap();
                        assert!(ui.get_account_add_open());
                        assert!(dispatch.is_foreground(&a1.activation));
                        assert!(FakeCatalog.load(&b_handle).unwrap().is_some());
                        if replace_b {
                            assert_eq!(
                                FakeCatalog.forget(&b_handle).unwrap(),
                                local_state::SessionRemoval::Removed
                            );
                            let replacement = session_handle(2, 2);
                            let mut saved_b = credentials(&b);
                            b.allow_replacement_resume(REPLACEMENT);
                            saved_b.token = REPLACEMENT.into();
                            profile.remember_after_expiry(replacement.clone(), saved_b);
                            store(&replacement, &b).set_draft(SAME_ROOM, None, B_DRAFT).unwrap();
                        }
                        if select_b_on_retry {
                            profile.set_add_rollback_unavailable(true);
                        }
                        cancel_from_back();
                        assert!(ui.get_account_add_open(), "wait for the dispatcher to restore A");
                        release.send(()).unwrap();

                        let a2 = loop {
                            let next = event(&mut events).await;
                            let restored = match &next {
                                Event::Foreground(Some(active)) if active.activation != a1.activation => {
                                    assert_eq!(active.handle, a_handle);
                                    Some(active.activation.clone())
                                }
                                _ => None,
                            };
                            apply_managed_event(
                                &ui, &handle, &dispatch, &mut workspace.borrow_mut(),
                                &shutdown, &list, next,
                                #[cfg(target_os = "macos")]
                                &file_drop,
                            );
                            if let Some(restored) = restored {
                                break restored;
                            }
                        };
                        assert_eq!(a1.activation.worker_id(), a2.worker_id());
                        assert!(!ui.get_signed_in(), "hold A's first restored snapshot");
                        while ui.get_account_add_open() {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                            mock_elapsed_time(Duration::from_millis(32));
                        }
                        assert!(ui.get_accounts_open());
                        let restored_focus = focused_label();
                        assert!(matches!(restored_focus.as_deref(), Some("Close accounts" | "Add account")));
                        assert_eq!(wait_for_workspace(&mut events, &a).await, a2);
                        mock_elapsed_time(Duration::from_millis(32));
                        assert!(ui.get_accounts_open());
                        assert_eq!(focused_label(), restored_focus);
                        assert_eq!(ui.get_draft().as_str(), A_NEWER);
                        assert_eq!(FakeCatalog.index().unwrap().active.as_ref(), Some(&a_handle));
                        if select_b_on_retry {
                            const LAST_EDIT: &str = "A latest edit during the catalogue failure";
                            ui.invoke_close_accounts();
                            let scope = dispatch.exit_scope(Some(&a2)).unwrap();
                            assert!(workspace.borrow().as_ref().unwrap().state.lock().unwrap()
                                .edit(LAST_EDIT.into(), false).is_some());
                            ui.invoke_request_quit();
                            assert!(ui.get_checking_drafts());
                            while ui.get_checking_drafts() {
                                tokio::time::sleep(Duration::from_millis(10)).await;
                                mock_elapsed_time(Duration::from_millis(32));
                            }
                            mock_elapsed_time(Duration::from_millis(32));
                            assert!(ui.get_exit_warning_open());
                            let visible_action = |label| {
                                ElementHandle::find_by_accessible_label(&ui, label)
                                    .find(|element| element.accessible_role() == Some(AccessibleRole::Button)
                                        && element.accessible_enabled() == Some(true))
                            };
                            assert!(visible_action("Try again").is_some());
                            assert!(visible_action("Quit without saving").is_none());
                            assert_eq!(focused_label().as_deref(), Some("Keep editing"));
                            visible_action("Keep editing").unwrap().invoke_accessible_default_action();
                            assert!(!ui.get_exit_warning_open());
                            assert!(dispatch.is_foreground(&a2));
                            assert!(FakeCatalog.load(&b_handle).unwrap().is_some());

                            assert!(FakeCatalog.set_active(&b_handle).unwrap());
                            profile.set_add_rollback_unavailable(false);
                            ui.invoke_abandon_unsaved_edits();
                            assert!(!ui.get_checking_drafts());
                            assert_eq!(
                                dispatch.stop_scoped_outcome(scope, ExitMode::DiscardUnwritten).await,
                                account_dispatch::StopOutcome::CatalogUnavailable
                            );
                            assert!(dispatch.is_foreground(&a2));
                            assert!(dispatch.stop_scoped(scope, ExitMode::Save).await);
                            assert!(task.await.unwrap().is_none());
                            let index = FakeCatalog.index().unwrap();
                            assert_eq!(index.active.as_ref(), Some(&b_handle));
                            assert_eq!(index.profiles, [a_handle.clone(), b_handle.clone()]);
                            assert_eq!(FakeCatalog.load(&b_handle).unwrap().unwrap().token, b.token);
                            assert_eq!(saved.try_draft(SAME_ROOM, None).unwrap(), LAST_EDIT);
                            a.assert_posts(&[]);
                            b.assert_posts(&[]);
                            ui.hide().unwrap();
                            return;
                        }
                        assert!(dispatch.check_drafts().await);
                        assert!(FakeCatalog.load(&b_handle).unwrap().is_none());
                        let index = FakeCatalog.index().unwrap();
                        if replace_b {
                            let replacement = session_handle(2, 2);
                            assert_eq!(index.profiles, [a_handle.clone(), replacement.clone()]);
                            assert!(FakeCatalog.load(&replacement).unwrap().unwrap().token == REPLACEMENT);
                            assert!(
                                account_dispatch::verify_remembered(
                                    replacement.clone(),
                                    Some(a_handle.clone()),
                                    index.active_revision,
                                )
                                .await
                                .is_ok_and(|proof| proof.is_some_and(|proof| proof.target == replacement)),
                                "replacement B must verify at its own server",
                            );
                            assert_eq!(store(&replacement, &b).try_draft(SAME_ROOM, None).unwrap(), B_DRAFT);
                        } else {
                            assert_eq!(index.profiles, [a_handle.clone()]);
                        }
                        assert_eq!(saved.try_draft(SAME_ROOM, None).unwrap(), A_NEWER);
                        assert!(dispatch.stop(ExitMode::Save).await);
                        assert!(task.await.unwrap().is_none());
                        a.assert_posts(&[]);
                        b.assert_posts(&[]);
                        ui.hide().unwrap();
                        return;
                    }
                    let b1 = wait_for_workspace(&mut events, &b).await;
                    assert!(!ui.get_accounts_open());
                    assert!(!ui.get_account_add_open());
                    assert!(ui.get_signed_in());
                    assert_eq!(ui.get_server_address().as_str(), b.origin);
                    assert!(ui.get_draft().is_empty(), "B displayed A's unsent edit");
                    assert!(dispatch.is_foreground(&b1));
                    assert!(!dispatch.is_foreground(&a1.activation));
                    let index = FakeCatalog.index().unwrap();
                    assert_eq!(index.active.as_ref(), Some(&b_handle));
                    assert_eq!(index.profiles, [a_handle.clone(), b_handle.clone()]);
                    assert!(dispatch.check_drafts().await);
                    assert_eq!(
                        store(&a_handle, &a).try_draft(SAME_ROOM, None).unwrap(),
                        A_NEWER
                    );
                    assert_eq!(
                        list.expected_pair.borrow().as_ref(),
                        Some(&[a_handle.clone(), b_handle.clone()])
                    );
                    let refresh = {
                        let workspace = workspace.borrow();
                        list.begin_refresh(
                            &ui,
                            &dispatch,
                            Some(&workspace.as_ref().unwrap().foreground),
                        )
                        .unwrap()
                    };
                    let (refresh, verified) = profile.spawn(refresh.read()).await.unwrap();
                    list.publish_refresh(&ui, &dispatch, refresh, verified);
                    assert!(!ui.global::<Accounts>().get_busy());
                    assert!(!ui.global::<Accounts>().get_can_add());

                    let action = |name| {
                        mock_elapsed_time(Duration::from_millis(35));
                        ElementHandle::find_by_accessible_label(&ui, name)
                            .find(|element| {
                                element.accessible_role() == Some(AccessibleRole::Button)
                            })
                            .unwrap_or_else(|| panic!("missing account action {name}"))
                    };
                    // Let the new signed-in frame settle before opening Accounts in B.
                    mock_elapsed_time(Duration::from_millis(32));
                    ui.invoke_open_accounts();
                    mock_elapsed_time(Duration::from_millis(32));
                    assert!(ui.get_accounts_open());
                    assert_eq!(focused_label().as_deref(), Some("Close accounts"));
                    let source = format!("fixture · @fixture · {}", a.origin);
                    action(&source).invoke_accessible_default_action();
                    let switch = action("Switch");
                    assert_eq!(switch.accessible_enabled(), Some(true));
                    switch.invoke_accessible_default_action();
                    let a2 = wait_for_workspace(&mut events, &a).await;
                    assert_eq!(a1.activation.worker_id(), a2.worker_id());
                    assert_ne!(a1.activation, a2);
                    assert!(dispatch.is_foreground(&a2));
                    assert!(!dispatch.is_foreground(&b1));
                    assert_eq!(
                        FakeCatalog.index().unwrap().active.as_ref(),
                        Some(&a_handle)
                    );
                    assert_eq!(ui.get_server_address().as_str(), a.origin);
                    assert_eq!(ui.get_draft().as_str(), A_NEWER);
                    assert!(dispatch.stop(ExitMode::Save).await);
                    assert!(task.await.unwrap().is_none());
                    a.assert_posts(&[]);
                    b.assert_posts(&[]);
                    ui.hide().unwrap();
                })
                .await;
            a.finish_and_assert_posts(&[]).await;
            b.finish_and_assert_posts(&[]).await;
        })
        .await;
        for &(cancel, replace, select) in cases {
            exercise(cancel, replace, select).await.expect("the isolated Add scenario timed out");
        }
        finished.set(true);
        slint::quit_event_loop().unwrap();
    })
    .unwrap();
    slint::run_event_loop_until_quit().unwrap();
    assert!(completed.get());
}

#[tokio::test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered account controls"]
async fn verified_switch_button_activates_b_and_preserves_a_writer() {
    use crate::{
        AccountRow, Handoff, ManagedAccounts, ManagedWorkspace, Postroom, UiState, accounts,
        startup_handoff_allowed, wire_managed_switch,
    };
    use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
    use slint::{ComponentHandle, PhysicalSize};
    use std::{cell::RefCell, collections::HashMap, rc::Rc, sync::Mutex};

    i_slint_backend_testing::init_no_event_loop();
    timeout(WAIT * 6, async {
        use super::super::owner_transfer::resumed_pair::resume_pair;

        let a = Server::start_named("verified-switch-a-token", "alpha").await;
        let b = Server::start_named("verified-switch-b-token", "beta").await;
        let resumed = resume_pair(&a, &b, |_| {}).await;
        let a_handle = resumed.a.clone();
        let b_handle = resumed.b.clone();
        let profile = resumed.profile.clone();
        profile
            .scope(async {
                store(&b_handle, &b)
                    .set_draft(SAME_ROOM, None, B_DRAFT)
                    .unwrap();
                let (dispatch, mut events, task) =
                    account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                        ForegroundPorts::default()
                    });
                assert!(startup_handoff_allowed(&resumed.view, false).await);
                let non_resume = Snapshot {
                    resumed_remembered: None,
                    ..resumed.view.as_ref().clone()
                };
                assert!(!startup_handoff_allowed(&non_resume, false).await);
                let other_origin = Snapshot {
                    server: b.origin.clone(),
                    ..resumed.view.as_ref().clone()
                };
                assert!(!startup_handoff_allowed(&other_origin, false).await);
                assert!(!resumed.commands.is_closed());
                assert_eq!(
                    resumed
                        .ports
                        .slot
                        .lock()
                        .unwrap()
                        .as_ref()
                        .map(|(_, epoch)| *epoch),
                    Some(resumed.view.epoch),
                );
                let Handoff::Adopted(activation) = resumed
                    .ownership
                    .transfer(
                        &tokio::runtime::Handle::current(),
                        resumed.commands.clone(),
                        dispatch.clone(),
                        resumed.view.epoch,
                    )
                    .await
                    .unwrap()
                else {
                    panic!("ordinary resume did not transfer its owner")
                };
                let Event::Foreground(Some(a1)) = event(&mut events).await else {
                    panic!("transferred owner did not publish its foreground")
                };
                assert_eq!(a1.activation, activation);
                assert!(resumed.commands.is_closed());
                assert!(resumed.ports.slot.lock().unwrap().is_none());
                let view = snapshot(&mut events, &a1, |view| {
                    view.selection.room.as_deref() == Some(SAME_ROOM)
                })
                .await;
                let submitted = edit(&view, ORIGINAL);
                let mut ack = a.hold_next_ack();
                assert!(dispatch.foreground(
                    &a1.activation,
                    Command::Send(view.epoch, room(), submitted.clone(), vec![]),
                ));
                ack.arrived().await;
                let newer = Draft {
                    edit: submitted.edit + 1,
                    text: A_NEWER.into(),
                };
                let index = FakeCatalog.index().unwrap();
                let row = |handle: &SessionHandle, server: &Server| accounts::Account {
                    handle: handle.clone(),
                    row: AccountRow {
                        server: server.origin.as_str().into(),
                        remembered: true,
                        state: "online".into(),
                        ..Default::default()
                    },
                };
                let mut rows = vec![row(&a_handle, &a), row(&b_handle, &b)];
                assert!(!accounts::verify_handoff_pair(&index, &mut rows[..1], &a_handle).await);
                rows[1].row.server = "https://example.invalid".into();
                assert!(!accounts::verify_handoff_pair(&index, &mut rows, &a_handle).await);
                let b_label = format!("beta · @beta · {}", b.origin);

                let ui = Postroom::new().unwrap();
                slint::select_bundled_translation("en").unwrap();
                ui.window().set_size(PhysicalSize::new(640, 500));
                ui.show().unwrap();
                ui.set_signed_in(true);
                let list = Rc::new(ManagedAccounts::default());
                let workspace = Rc::new(RefCell::new(Some(ManagedWorkspace {
                    foreground: a1.clone().into(),
                    state: Arc::new(Mutex::new(UiState {
                        pending: HashMap::from([(room(), newer)]),
                        view,
                        ..Default::default()
                    })),
                })));
                wire_managed_switch(&ui, dispatch.clone(), workspace.clone(), list.clone());
                let refresh_pair = async |rows: Vec<accounts::Account<SessionHandle>>| {
                    let refresh = {
                        let workspace = workspace.borrow();
                        let active = workspace.as_ref().unwrap();
                        list.begin_refresh(&ui, &dispatch, Some(&active.foreground))
                            .unwrap()
                    };
                    let index = FakeCatalog.index().unwrap();
                    let refreshed = refresh.verify_rows(index, rows).await;
                    list.publish_refresh(&ui, &dispatch, refresh, Some(refreshed));
                };
                let rows = || vec![row(&a_handle, &a), row(&b_handle, &b)];
                refresh_pair(rows()).await;
                let button = |label: &str| {
                    let manager = ElementHandle::find_by_accessible_label(&ui, "Accounts")
                        .find(|element| element.accessible_role() == Some(AccessibleRole::Groupbox))
                        .expect("rendered Accounts group");
                    manager
                        .query_descendants()
                        .match_accessible_label(label)
                        .find_all()
                        .into_iter()
                        .find(|element| element.accessible_role() == Some(AccessibleRole::Button))
                        .unwrap_or_else(|| panic!("missing account action {label}"))
                };
                let switch_to = |label: &str| {
                    mock_elapsed_time(Duration::from_millis(35));
                    ui.invoke_open_accounts();
                    mock_elapsed_time(Duration::from_millis(35));
                    assert!(ui.get_accounts_open());
                    button(label).invoke_accessible_default_action();
                    mock_elapsed_time(Duration::from_millis(35));
                    let switch = button("Switch");
                    assert_eq!(switch.accessible_enabled(), Some(true));
                    switch.invoke_accessible_default_action();
                };
                switch_to(&b_label);

                let b1 = loop {
                    if let Event::Foreground(Some(active)) = event(&mut events).await {
                        break active;
                    }
                };
                assert_eq!(b1.handle, b_handle);
                assert_ne!(b1.activation, a1.activation);
                assert!(!dispatch.is_foreground(&a1.activation));
                assert!(dispatch.is_foreground(&b1.activation));
                assert_eq!(
                    FakeCatalog.index().unwrap().active.as_ref(),
                    Some(&b_handle)
                );
                let view = snapshot(&mut events, &b1, |view| {
                    view.server == b.origin && view.selection.room.as_deref() == Some(SAME_ROOM)
                })
                .await;
                assert_eq!(view.draft.text, B_DRAFT);
                assert!(dispatch.check_drafts().await);
                assert_eq!(
                    store(&a_handle, &a).try_draft(SAME_ROOM, None).unwrap(),
                    A_NEWER
                );
                let b_final = "B text before returning to A";
                *workspace.borrow_mut() = Some(ManagedWorkspace {
                    foreground: b1.clone().into(),
                    state: Arc::new(Mutex::new(UiState {
                        pending: HashMap::from([(room(), edit(&view, b_final))]),
                        view,
                        ..Default::default()
                    })),
                });
                ui.set_busy(false);
                let mut unverified = rows();
                unverified[0].row.server = "https://example.invalid".into();
                refresh_pair(unverified).await;
                assert!(ui.global::<crate::Accounts>().get_busy());
                refresh_pair(rows()).await;
                let a_label = format!("alpha · @alpha · {}", a.origin);
                ui.invoke_close_accounts();
                ui.window().set_size(PhysicalSize::new(1180, 740));
                mock_elapsed_time(Duration::from_millis(35));
                assert!(!ui.get_accounts_open());
                let a_tab = ElementHandle::find_by_accessible_label(&ui, &a_label)
                    .find(|element| element.accessible_role() == Some(AccessibleRole::Button))
                    .expect("A workspace tab");
                assert_eq!(a_tab.accessible_enabled(), Some(true));
                a_tab.invoke_accessible_default_action();
                let a2 = loop {
                    if let Event::Foreground(Some(active)) = event(&mut events).await {
                        break active;
                    }
                };
                assert_eq!(a2.handle, a_handle);
                assert_eq!(a1.activation.worker_id(), a2.activation.worker_id());
                assert_ne!(a1.activation, a2.activation);
                assert!(!dispatch.is_foreground(&b1.activation));
                let returned = snapshot(&mut events, &a2, |view| {
                    view.server == a.origin && view.selection.room.as_deref() == Some(SAME_ROOM)
                })
                .await;
                assert_eq!(returned.draft.text, A_NEWER);
                assert!(!returned.channel_delivery.attempt.is_empty());
                ack.release();
                let acknowledged = snapshot(&mut events, &a2, |view| {
                    view.channel_delivery.attempt.is_empty()
                })
                .await;
                assert_eq!(acknowledged.draft.text, A_NEWER);
                assert!(store(&a_handle, &a).pending_sends().unwrap().is_empty());
                a.reveal_acked_post();
                a.assert_posts(&[ORIGINAL]);

                // Keep the enabled A1 action on screen while the catalog replaces A1.
                let (b2, view) = visit(&dispatch, &mut events, Some(&a2), &b_handle, &b).await;
                *workspace.borrow_mut() = Some(ManagedWorkspace {
                    foreground: b2.clone().into(),
                    state: Arc::new(Mutex::new(UiState {
                        view,
                        ..Default::default()
                    })),
                });
                ui.set_busy(false);
                refresh_pair(rows()).await;
                assert!(!ui.global::<crate::Accounts>().get_busy());
                let renewed = session_handle(1, 2);
                FakeCatalog.forget(&a_handle).unwrap();
                assert!(FakeCatalog.load(&a_handle).unwrap().is_none());
                profile.remember_after_expiry(renewed.clone(), credentials(&a));
                let replacement = FakeCatalog.index().unwrap();
                let scope = dispatch.exit_scope(Some(&b2.activation)).unwrap();

                switch_to(&a_label);
                assert!(dispatch.check_drafts().await);
                assert!(dispatch.exit_scope(Some(&b2.activation)) == Some(scope));
                assert_eq!(FakeCatalog.index().unwrap().active, Some(b_handle.clone()));
                workspace
                    .borrow()
                    .as_ref()
                    .unwrap()
                    .finish_switch(&ui, None);

                let mut renewed_rows = vec![row(&renewed, &a), row(&b_handle, &b)];
                assert!(
                    accounts::verify_handoff_pair(&replacement, &mut renewed_rows, &b_handle).await
                );
                refresh_pair(renewed_rows).await;
                assert!(ui.global::<crate::Accounts>().get_busy());
                ui.invoke_open_accounts();
                mock_elapsed_time(Duration::from_millis(35));
                button(&a_label).invoke_accessible_default_action();
                mock_elapsed_time(Duration::from_millis(35));
                let switch = button("Switch");
                assert_eq!(switch.accessible_enabled(), Some(false));
                switch.invoke_accessible_default_action();
                assert!(dispatch.check_drafts().await);
                assert!(dispatch.exit_scope(Some(&b2.activation)) == Some(scope));
                assert_eq!(
                    FakeCatalog.index().unwrap().active_revision,
                    replacement.active_revision
                );

                assert!(dispatch.stop(ExitMode::Save).await);
                assert!(task.await.unwrap().is_none());
                assert_eq!(
                    store(&b_handle, &b).try_draft(SAME_ROOM, None).unwrap(),
                    b_final
                );
                a.assert_posts(&[ORIGINAL]);
                b.assert_posts(&[]);
                ui.hide().unwrap();
            })
            .await;
        a.finish_and_assert_posts(&[ORIGINAL]).await;
        b.finish_and_assert_posts(&[]).await;
    })
    .await
    .expect("verified account switch button regression timed out");
}

#[tokio::test]
async fn stale_resume_401_preserves_the_active_replacement_and_b() {
    exercise_switch(LateResponse::StaleResumeUnauthorized).await;
}

#[test]
fn system_quit_drains_accounts_before_the_new_foreground_reaches_the_ui() {
    use crate::{Postroom, UiState, shutdown};
    use std::{collections::HashMap, sync::Mutex};

    i_slint_backend_testing::init_no_event_loop();
    let ui = Postroom::new().unwrap();
    // The synchronous quit callback uses Handle::block_on while the dispatcher is still running.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let (a_handle, b_handle) = (session_handle(1, 1), session_handle(2, 1));
    let (a, b) = runtime.block_on(async {
        (
            Server::start("system-quit-a-token").await,
            Server::start("system-quit-b-token").await,
        )
    });
    let profile = SharedProfile::new(vec![
        (a_handle.clone(), credentials(&a)),
        (b_handle.clone(), credentials(&b)),
    ]);
    let (dispatch, mut events, task, a1, view) = runtime.block_on(profile.scope(async {
        let (dispatch, mut events, task) =
            account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                ForegroundPorts::default()
            });
        let (a1, view) = visit(&dispatch, &mut events, None, &a_handle, &a).await;
        (dispatch, events, task, a1, view)
    }));
    let final_a = Draft {
        edit: view.draft.edit + 100,
        text: A_NEWER.into(),
    };
    let display = a1.ports.draft_display.clone();
    assert!(display.render(&view, &HashMap::new()));
    let state = Arc::new(Mutex::new(UiState {
        view,
        pending: HashMap::from([(room(), final_a.clone())]),
        draft_display: display,
        ..Default::default()
    }));
    let shutdown = shutdown::Shutdown::default();
    shutdown::wire_managed_exit(
        &shutdown,
        &ui,
        Some((&state, &a1.activation, &a1.ports)),
        &dispatch,
        runtime.handle(),
    );
    shutdown.install(|_, managed| {
        assert!(managed);
        Ok(())
    });

    let b1 = runtime.block_on(profile.scope(async {
        // The switch queues A's final edit before deactivation, but the
        // window still holds A's frame until it observes the new visit.
        let epoch = state.lock().unwrap().view.epoch;
        assert!(dispatch.foreground(&a1.activation, Command::Edit(epoch, room(), final_a)));
        let (b1, view) = visit(&dispatch, &mut events, Some(&a1), &b_handle, &b).await;
        assert!(dispatch.foreground(
            &b1.activation,
            Command::Edit(view.epoch, room(), edit(&view, B_DRAFT)),
        ));
        b1
    }));
    assert!(dispatch.is_foreground(&b1.activation));
    assert!(!dispatch.is_foreground(&a1.activation));
    ui.invoke_request_quit();
    assert!(!ui.get_checking_drafts());
    assert!(dispatch.is_foreground(&b1.activation));

    // B's publication was deliberately never delivered to the window.
    shutdown.finish(&ui);
    shutdown.result().unwrap();
    runtime.block_on(profile.scope(async {
        assert!(timeout(WAIT, task).await.unwrap().unwrap().is_none());
        assert_eq!(
            store(&a_handle, &a).try_draft(SAME_ROOM, None).unwrap(),
            A_NEWER,
        );
        assert_eq!(
            store(&b_handle, &b).try_draft(SAME_ROOM, None).unwrap(),
            B_DRAFT,
        );
        a.assert_posts(&[]);
        b.assert_posts(&[]);
    }));
    runtime.block_on(async {
        a.finish_and_assert_posts(&[]).await;
        b.finish_and_assert_posts(&[]).await;
    });
}

#[tokio::test]
async fn manual_session_only_owns_its_writer_without_demoting_saved_accounts() {
    timeout(WAIT * 4, async {
        let a = Server::start("temporary-a-token").await;
        let b = Server::start("remembered-b-token").await;
        let b_handle = session_handle(2, 1);
        let profile = SharedProfile::new(vec![(b_handle.clone(), credentials(&b))]);
        profile
            .scope(async {
                store(&b_handle, &b)
                    .set_draft(SAME_ROOM, None, B_DRAFT)
                    .unwrap();
                let (dispatch, mut events, task) =
                    account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                        ForegroundPorts::default()
                    });
                let index = FakeCatalog.index().unwrap();
                let mut auth = ManualAuth::default();
                let (attempt, request) = auth.begin(
                    None,
                    b.origin.clone(),
                    "fixture".into(),
                    "synthetic-password".into(),
                );
                let mut intent = dispatch
                    .begin_manual(attempt.clone(), None, None, index.active_revision)
                    .unwrap();
                assert!(matches!(
                    auth.complete(request.execute().await),
                    Some((_, Outcome::Verified))
                ));
                let client = auth.take_verified(&attempt).unwrap();
                let result = dispatch
                    .submit_manual(&mut intent, &attempt, client)
                    .unwrap();
                assert!(result.await.unwrap().is_err());
                assert_eq!(
                    FakeCatalog.index().unwrap().profiles.as_slice(),
                    &[b_handle.clone()]
                );

                let (attempt, request) = auth.begin(
                    None,
                    a.origin.clone(),
                    "fixture".into(),
                    "synthetic-password".into(),
                );
                let mut intent = dispatch
                    .begin_manual(attempt.clone(), None, None, index.active_revision)
                    .unwrap();
                assert!(matches!(
                    auth.complete(request.execute().await),
                    Some((_, Outcome::Verified))
                ));
                let client = auth.take_verified(&attempt).unwrap();
                let result = dispatch
                    .submit_manual(&mut intent, &attempt, client)
                    .unwrap();
                let Some(ManualSignIn::SessionOnly(visit)) = result.await.unwrap().unwrap() else {
                    panic!("expected an exclusive session-only visit");
                };
                assert!(dispatch.is_foreground(&visit.activation));
                loop {
                    match event(&mut events).await {
                        Event::SessionOnly(published) => {
                            assert_eq!(published.activation, visit.activation);
                            assert!(Arc::ptr_eq(&published.ports.slot, &visit.ports.slot));
                            break;
                        }
                        Event::Snapshot(..) => panic!("temporary snapshot preceded its visit"),
                        _ => {}
                    }
                }
                let current = FakeCatalog.index().unwrap();
                assert!(current.active.is_none());
                assert_eq!(current.profiles.as_slice(), &[b_handle.clone()]);
                assert!(
                    dispatch
                        .switch(Selection {
                            target: b_handle.clone(),
                            expected: None,
                            foreground: Some(visit.activation.clone()),
                            revision: current.active_revision,
                        })
                        .is_none()
                );
                let view = loop {
                    if let Event::Snapshot(activation, view) = event(&mut events).await
                        && activation == visit.activation
                        && view.selection.room.as_deref() == Some(SAME_ROOM)
                    {
                        break view;
                    }
                };
                assert_eq!(view.server, a.origin);
                assert!(visit.ports.slot.lock().unwrap().is_some());
                let text = "A entered text in its temporary session";
                assert!(dispatch.foreground(
                    &visit.activation,
                    Command::Edit(view.epoch, room(), edit(&view, text)),
                ));
                let scope = dispatch.exit_scope(Some(&visit.activation)).unwrap();
                assert!(dispatch.stop_scoped(scope, ExitMode::Save).await);
                assert!(task.await.unwrap().is_none());
                let saved = super::super::credentials::open_account(&a.origin, SAME_USER).unwrap();
                assert_eq!(saved.try_draft(SAME_ROOM, None).unwrap(), text);
                assert_eq!(
                    store(&b_handle, &b).try_draft(SAME_ROOM, None).unwrap(),
                    B_DRAFT
                );
                a.assert_posts(&[]);
                b.assert_posts(&[]);
            })
            .await;
        a.finish_and_assert_posts(&[]).await;
        b.finish_and_assert_posts(&[]).await;
    })
    .await
    .expect("temporary account regression timed out");
}

#[tokio::test]
async fn sign_out_a_allows_b_from_the_current_login_route() {
    timeout(WAIT * 4, async {
        let a = Server::start("sign-out-a-token").await;
        let b = Server::start("sign-out-b-token").await;
        let a_handle = session_handle(1, 1);
        let b_handle = session_handle(2, 1);
        let profile = SharedProfile::new(vec![
            (a_handle.clone(), credentials(&a)),
            (b_handle.clone(), credentials(&b)),
        ]);
        profile
            .scope(async {
                let pending = PendingSend {
                    pending_id: "b-when-a-signs-out".into(),
                    channel_id: SAME_ROOM.into(),
                    root_id: None,
                    body: "B pending send".into(),
                    file_ids: vec![],
                };
                let mut saved_b = store(&b_handle, &b);
                saved_b.set_draft(SAME_ROOM, None, B_DRAFT).unwrap();
                saved_b.record_send(&pending).unwrap();
                drop(saved_b);

                let (dispatch, mut events, task) =
                    account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                        ForegroundPorts::default()
                    });
                let old_login = dispatch.exit_scope(None).unwrap();
                let (a1, view) = visit(&dispatch, &mut events, None, &a_handle, &a).await;
                assert!(dispatch.foreground(&a1.activation, Command::SignOut(view.epoch)));
                loop {
                    if let Event::Foreground(None) = event(&mut events).await {
                        break;
                    }
                }
                let login = dispatch.exit_scope(None).unwrap();
                let index = FakeCatalog.index().unwrap();
                assert_eq!(index.profiles, [b_handle.clone()]);
                assert!(index.active.is_none());

                let select_b = || Selection {
                    target: b_handle.clone(),
                    expected: None,
                    revision: index.active_revision,
                    foreground: None,
                };
                assert!(dispatch.switch_scoped(login, select_b()).is_some());
                assert!(dispatch.switch_scoped(old_login, select_b()).is_none());
                let b1 = loop {
                    if let Event::Foreground(Some(active)) = event(&mut events).await {
                        break active;
                    }
                };
                assert_eq!(b1.handle, b_handle);
                let view = snapshot(&mut events, &b1, |view| {
                    view.server == b.origin && view.selection.room.as_deref() == Some(SAME_ROOM)
                })
                .await;
                assert_eq!(view.draft.text, B_DRAFT);
                assert!(dispatch.stop(ExitMode::Save).await);
                assert!(task.await.unwrap().is_none());
                assert_eq!(store(&b_handle, &b).pending_sends().unwrap(), vec![pending]);
                a.assert_posts(&[]);
                b.assert_posts(&[]);
            })
            .await;
        a.finish_and_assert_posts(&[]).await;
        b.finish_and_assert_posts(&[]).await;
    })
    .await
    .expect("sign-out to remembered account regression timed out");
}

#[tokio::test]
async fn late_manual_login_does_not_cancel_b_switch_or_change_its_draft() {
    late_manual_login_preserves_switch(false).await;
}

#[tokio::test]
async fn newer_switch_ticket_rejects_late_login_from_the_same_visit() {
    late_manual_login_preserves_switch(true).await;
}

async fn late_manual_login_preserves_switch(same_visit: bool) {
    timeout(WAIT * 6, async {
        let a = Server::start("late-manual-a-token").await;
        let b = Server::start("late-manual-b-token").await;
        let a_handle = session_handle(1, 1);
        let b_handle = session_handle(2, 1);
        let profile = SharedProfile::new(vec![
            (a_handle.clone(), credentials(&a)),
            (b_handle.clone(), credentials(&b)),
        ]);
        profile
            .scope(async {
                let pending = PendingSend {
                    pending_id: "b-before-late-login".into(),
                    channel_id: SAME_ROOM.into(),
                    root_id: None,
                    body: "B pending send".into(),
                    file_ids: vec![],
                };
                store(&b_handle, &b).record_send(&pending).unwrap();
                let (arrived, switching) = oneshot::channel();
                let (release, released) = oneshot::channel();
                let mut barrier = Some((arrived, released));
                let switch_source = b_handle.clone();
                let (dispatch, mut events, task) = account_dispatch::spawn(
                    move |target, expected, revision| {
                        let hold = if expected.as_ref() == Some(&switch_source) {
                            barrier.take()
                        } else {
                            None
                        };
                        async move {
                            if let Some((arrived, released)) = hold {
                                arrived.send(()).unwrap();
                                released.await.unwrap();
                            }
                            account_dispatch::verify_remembered(target, expected, revision).await
                        }
                    },
                    |_| ForegroundPorts::default(),
                );
                let (source, source_view) = if same_visit {
                    visit(&dispatch, &mut events, None, &b_handle, &b).await
                } else {
                    visit(&dispatch, &mut events, None, &a_handle, &a).await
                };
                let login_index = FakeCatalog.index().unwrap();
                let login_scope = dispatch.exit_scope(Some(&source.activation)).unwrap();
                let mut auth = ManualAuth::default();
                let (id, request) = auth.begin(
                    None,
                    a.origin.clone(),
                    "fixture".into(),
                    "synthetic-password".into(),
                );
                let mut intent = dispatch
                    .begin_manual(
                        id.clone(),
                        Some(&source.activation),
                        login_index.active,
                        login_index.active_revision,
                    )
                    .unwrap();
                let mut login = a.hold_next_login();
                let request = tokio::spawn(request.execute());
                login.arrived().await;

                let (b1, view) = if same_visit {
                    (source, source_view)
                } else {
                    visit(&dispatch, &mut events, Some(&source), &b_handle, &b).await
                };
                assert!(dispatch.foreground(
                    &b1.activation,
                    Command::Edit(view.epoch, room(), edit(&view, B_DRAFT))
                ));
                let index = FakeCatalog.index().unwrap();
                let b_scope = dispatch.exit_scope(Some(&b1.activation)).unwrap();
                assert_eq!(b_scope == login_scope, same_visit);
                assert_eq!(
                    index.active_revision == login_index.active_revision,
                    same_visit
                );
                assert!(
                    dispatch
                        .switch(Selection {
                            target: a_handle.clone(),
                            expected: index.active.clone(),
                            revision: index.active_revision,
                            foreground: Some(b1.activation.clone()),
                        })
                        .is_some()
                );
                switching.await.unwrap();
                // The held Switch must leave B's visit and revision unchanged.
                assert!(dispatch.exit_scope(Some(&b1.activation)) == Some(b_scope));
                let held_index = FakeCatalog.index().unwrap();
                assert_eq!(held_index.active, Some(b_handle.clone()));
                assert_eq!(held_index.active_revision, index.active_revision);

                login.release();
                assert!(matches!(
                    auth.complete(request.await.unwrap()),
                    Some((_, Outcome::Verified))
                ));
                let client = auth.take_verified(&id).unwrap();
                assert!(dispatch.submit_manual(&mut intent, &id, client).is_none());
                assert!(dispatch.exit_scope(Some(&b1.activation)) == Some(b_scope));
                assert_eq!(
                    FakeCatalog.index().unwrap().active_revision,
                    index.active_revision
                );
                release.send(()).unwrap();

                let returned = loop {
                    if let Event::Foreground(Some(active)) = event(&mut events).await {
                        break active;
                    }
                };
                assert_eq!(returned.handle, a_handle);
                assert_ne!(returned.activation.worker_id(), b1.activation.worker_id());
                assert!(!dispatch.is_foreground(&b1.activation));
                assert!(dispatch.is_foreground(&returned.activation));
                let committed = FakeCatalog.index().unwrap();
                assert_eq!(committed.active, Some(a_handle));
                assert_eq!(committed.active_revision, index.active_revision + 1);
                assert!(dispatch.check_drafts().await);
                assert!(dispatch.stop(ExitMode::Save).await);
                assert!(task.await.unwrap().is_none());
                let saved = store(&b_handle, &b);
                assert_eq!(saved.try_draft(SAME_ROOM, None).unwrap(), B_DRAFT);
                assert_eq!(saved.pending_sends().unwrap(), vec![pending]);
            })
            .await;
        a.finish_and_assert_posts(&[]).await;
        b.finish_and_assert_posts(&[]).await;
    })
    .await
    .expect("late manual login regression timed out");
}

#[tokio::test]
async fn reopened_dispatcher_restores_selected_account_and_keeps_drafts_isolated() {
    timeout(WAIT * 6, async {
        let a = Server::start("dispatcher-reopen-a-token").await;
        let b = Server::start("dispatcher-reopen-b-token").await;
        let (a_handle, b_handle) = (session_handle(1, 1), session_handle(2, 1));
        let profile = SharedProfile::new(vec![
            (a_handle.clone(), credentials(&a)),
            (b_handle.clone(), credentials(&b)),
        ]);
        let (a_worker, b_worker, address, revision) = profile
            .scope(async {
                let (dispatch, mut events, task) =
                    account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                        ForegroundPorts::default()
                    });
                let (a1, view) = visit(&dispatch, &mut events, None, &a_handle, &a).await;
                let view = wait_for_confirmed_history(&mut events, &a1, view).await;
                let mut ack = a.hold_next_ack();
                let sent = edit(&view, ORIGINAL);
                assert!(dispatch.foreground(
                    &a1.activation,
                    Command::Send(view.epoch, room(), sent.clone(), vec![]),
                ));
                ack.arrived().await;
                assert!(dispatch.foreground(
                    &a1.activation,
                    Command::Edit(
                        view.epoch,
                        room(),
                        Draft {
                            edit: sent.edit + 1,
                            text: A_NEWER.into()
                        },
                    ),
                ));
                let _ = snapshot(&mut events, &a1, |view| {
                    view.draft.text == A_NEWER && !view.channel_delivery.attempt.is_empty()
                })
                .await;
                ack.release();
                let _ = snapshot(&mut events, &a1, |view| {
                    view.draft.text == A_NEWER && view.channel_delivery.attempt.is_empty()
                })
                .await;
                a.reveal_acked_post();

                let (b1, view) = visit(&dispatch, &mut events, Some(&a1), &b_handle, &b).await;
                let view = wait_for_confirmed_history(&mut events, &b1, view).await;
                assert!(view.draft.text.is_empty());
                assert!(dispatch.foreground(
                    &b1.activation,
                    Command::Edit(view.epoch, room(), edit(&view, B_DRAFT)),
                ));
                let _ = snapshot(&mut events, &b1, |view| view.draft.text == B_DRAFT).await;
                assert!(
                    dispatch.stop(ExitMode::Save).await,
                    "first Quit after switching to B failed"
                );
                assert!(task.await.unwrap().is_none());
                let index = FakeCatalog.index().unwrap();
                assert_eq!(index.active.as_ref(), Some(&b_handle));
                (
                    a1.activation.worker_id().clone(),
                    b1.activation.worker_id().clone(),
                    view.history_address.clone().unwrap(),
                    index.active_revision,
                )
            })
            .await;

        // Create fresh catalog and dispatcher state. Only the saved account
        // selection, synthetic credentials and real draft files carry over.
        let reopened = profile.reopen_catalog();
        drop(profile);
        reopened
            .scope(async {
                let index = FakeCatalog.index().unwrap();
                assert_eq!(index.profiles, [a_handle.clone(), b_handle.clone()]);
                assert_eq!(index.active.as_ref(), Some(&b_handle));
                assert_eq!(index.active_revision, revision);
                let (dispatch, mut events, task) =
                    account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                        ForegroundPorts::default()
                    });
                let mut verify = b.hold_next_resume();
                assert!(
                    dispatch
                        .switch(Selection {
                            target: index.active.clone().unwrap(),
                            expected: index.active,
                            revision: index.active_revision,
                            foreground: None,
                        })
                        .is_some()
                );
                verify.arrived().await;
                while let Ok(frame) = events.try_recv() {
                    assert!(!matches!(
                        frame,
                        Event::Foreground(Some(_)) | Event::Snapshot(..)
                    ));
                }
                verify.release();
                let b2 = loop {
                    if let Event::Foreground(Some(active)) = event(&mut events).await {
                        break active;
                    }
                };
                assert_eq!(b2.handle, b_handle);
                assert_ne!(b2.activation.worker_id(), &b_worker);
                let view = snapshot(&mut events, &b2, |view| view.history_address.is_some()).await;
                assert_eq!(view.server, b.origin);
                assert_eq!(view.history_address.as_ref(), Some(&address));
                assert_eq!(view.draft.text, B_DRAFT);
                assert_eq!(FakeCatalog.index().unwrap().active_revision, revision);

                let (a2, view) = visit(&dispatch, &mut events, Some(&b2), &a_handle, &a).await;
                assert_ne!(a2.activation.worker_id(), &a_worker);
                let view = wait_for_confirmed_history(&mut events, &a2, view).await;
                assert_eq!(view.draft.text, A_NEWER);
                assert!(view.channel_delivery.attempt.is_empty());
                assert!(view.posts.iter().any(|post| post.body == ORIGINAL));
                assert!(
                    dispatch.stop(ExitMode::Save).await,
                    "Quit after reopening and switching to A failed"
                );
                assert!(task.await.unwrap().is_none());
                for (handle, server, expected) in
                    [(&a_handle, &a, A_NEWER), (&b_handle, &b, B_DRAFT)]
                {
                    let disk = store(handle, server);
                    assert_eq!(disk.try_draft(SAME_ROOM, None).unwrap(), expected);
                    assert!(disk.pending_sends().unwrap().is_empty());
                }
            })
            .await;
        a.finish_and_assert_posts(&[ORIGINAL]).await;
        b.finish_and_assert_posts(&[]).await;
    })
    .await
    .expect("dispatcher reopen regression timed out");
}

async fn wait_for_confirmed_history(
    events: &mut mpsc::UnboundedReceiver<Event>,
    foreground: &Foreground,
    view: Arc<Snapshot>,
) -> Arc<Snapshot> {
    if view.history_address.is_some() {
        view
    } else {
        snapshot(events, foreground, |view| view.history_address.is_some()).await
    }
}

#[tokio::test]
async fn resumed_owner_handoff_preserves_its_in_flight_send_and_newer_edit() {
    timeout(WAIT * 4, async {
        let server = Server::start("handoff-token").await;
        let handle = session_handle(1, 1);
        let profile = SharedProfile::new(vec![(handle.clone(), credentials(&server))]);
        profile
            .scope(async {
                assert!(FakeCatalog.set_active(&handle).unwrap());
                let revision = FakeCatalog.index().unwrap().active_revision;
                let (commands, requests) = mpsc::unbounded_channel();
                let (publish, mut views) = mpsc::unbounded_channel();
                let ports = ForegroundPorts::default();
                let mut legacy =
                    crate::controller::spawn_with_test_catalog(crate::controller::run(
                        requests,
                        move |view| {
                            let _ = publish.send(view);
                        },
                        ports.slot.clone(),
                        ports.navigation,
                        ports.visibility,
                        ports.posting_visibility,
                        ports.draft_display,
                        mpsc::channel(1).0,
                    ));
                assert!(commands.send(Command::Resume).is_ok());
                let view = loop {
                    let view = views.recv().await.unwrap();
                    if view.selection.room.as_deref() == Some(SAME_ROOM) && !view.busy {
                        break view;
                    }
                };
                let mut ack = server.hold_next_ack();
                let submitted = edit(&view, ORIGINAL);
                assert!(
                    commands
                        .send(Command::Send(view.epoch, room(), submitted.clone(), vec![]))
                        .is_ok()
                );
                ack.arrived().await;
                let pending = store(&handle, &server).pending_sends().unwrap();
                assert_eq!(pending.len(), 1);
                assert!(!pending[0].pending_id.is_empty());
                assert_eq!(pending[0].body, ORIGINAL);
                let newer = Draft {
                    edit: submitted.edit + 1,
                    text: A_NEWER.into(),
                };
                assert!(
                    commands
                        .send(Command::Edit(view.epoch, room(), newer))
                        .is_ok()
                );

                let (dispatch, mut events, task) = account_dispatch::spawn(
                    |_, _, _| async { panic!("a transfer must not start a second worker") },
                    |_| ForegroundPorts::default(),
                );
                assert!(
                    crate::transfer_workspace_owner(&commands, &mut legacy, &dispatch, view.epoch)
                        .await
                        .is_ok()
                );
                assert!(commands.is_closed());
                assert!(ports.slot.lock().unwrap().is_none());
                let foreground = loop {
                    if let Event::Foreground(Some(active)) = event(&mut events).await {
                        break active;
                    }
                };
                assert_eq!(foreground.handle, handle);
                assert_eq!(FakeCatalog.index().unwrap().active_revision, revision);
                let transferred = snapshot(&mut events, &foreground, |view| {
                    view.selection.room.as_deref() == Some(SAME_ROOM) && view.draft.text == A_NEWER
                })
                .await;
                assert_eq!(
                    transferred.channel_delivery.attempt.as_str(),
                    pending[0].pending_id.as_str()
                );
                assert_eq!(store(&handle, &server).pending_sends().unwrap(), pending);
                ack.release();
                // Keep the post hidden from history until the original ACK clears the outbox.
                let acknowledged = snapshot(&mut events, &foreground, |view| {
                    view.draft.text == A_NEWER && view.channel_delivery.attempt.is_empty()
                })
                .await;
                assert!(store(&handle, &server).pending_sends().unwrap().is_empty());
                server.reveal_acked_post();
                assert!(
                    dispatch
                        .foreground(&foreground.activation, Command::Refresh(acknowledged.epoch))
                );
                let view = snapshot(&mut events, &foreground, |view| {
                    view.draft.text == A_NEWER
                        && view.channel_delivery.attempt.is_empty()
                        && view.posts.iter().any(|post| post.body == ORIGINAL)
                })
                .await;
                assert_eq!(view.draft.edit, submitted.edit + 1);
                assert!(dispatch.stop(ExitMode::Save).await);
                assert!(task.await.unwrap().is_none());
                assert_eq!(
                    store(&handle, &server).try_draft(SAME_ROOM, None).unwrap(),
                    A_NEWER
                );
                server.assert_posts(&[ORIGINAL]);
            })
            .await;
        server.finish_and_assert_posts(&[ORIGINAL]).await;
    })
    .await
    .unwrap();
}

enum LateResponse {
    Ack,
    Unauthorized,
    StaleResumeUnauthorized,
}

async fn exercise_switch(response: LateResponse) {
    let delayed_ack = matches!(response, LateResponse::Ack);
    timeout(WAIT * 4, async {
        let a = Server::start("dispatch-a-token").await;
        let b = Server::start("dispatch-b-token").await;
        let old_a = session_handle(1, 1);
        let b_handle = session_handle(2, 1);
        let profile = SharedProfile::new(vec![
            (old_a.clone(), credentials(&a)),
            (b_handle.clone(), credentials(&b)),
        ]);
        profile
            .scope(async {
                let mut original_b_store = store(&b_handle, &b);
                original_b_store
                    .set_draft(SAME_ROOM, None, "B before editing")
                    .unwrap();
                original_b_store
                    .record_send(&PendingSend {
                        pending_id: "preexisting-b-attempt".into(),
                        channel_id: SAME_ROOM.into(),
                        root_id: None,
                        body: "B preexisting pending send".into(),
                        file_ids: vec![],
                    })
                    .unwrap();
                let b_pending = original_b_store.pending_sends().unwrap();
                drop(original_b_store);

                let (dispatch, mut events, task) =
                    account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                        ForegroundPorts::default()
                    });
                let (a1, a_view) = visit(&dispatch, &mut events, None, &old_a, &a).await;
                let submitted = edit(&a_view, ORIGINAL);
                let mut ack = delayed_ack.then(|| a.hold_next_ack());
                assert!(dispatch.foreground(
                    &a1.activation,
                    Command::Send(a_view.epoch, room(), submitted.clone(), vec![],)
                ));
                let denied = if let Some(ack) = &mut ack {
                    ack.arrived().await;
                    None
                } else {
                    snapshot(&mut events, &a1, |view| {
                        view.channel_delivery.attempt.is_empty()
                            && view.posts.iter().any(|post| post.body == ORIGINAL)
                    })
                    .await;
                    let mut denied = a.hold_next_directory_401();
                    assert!(dispatch.foreground(&a1.activation, Command::Refresh(a_view.epoch)));
                    denied.arrived().await;
                    Some(denied)
                };
                a.assert_posts(&[ORIGINAL]);

                let stale_resume = if matches!(response, LateResponse::StaleResumeUnauthorized) {
                    // This resume captures A1 without starting a second writer.
                    let mut controller = Controller::default();
                    let mut denied = a.hold_next_resume_401();
                    controller.command(Command::Resume);
                    denied.arrived().await;
                    Some((controller, denied))
                } else {
                    None
                };

                // Edit and Deactivate must be observed in order by A's worker.
                let newer = Draft {
                    edit: submitted.edit + 1,
                    text: A_NEWER.into(),
                };
                assert!(
                    dispatch.foreground(&a1.activation, Command::Edit(a_view.epoch, room(), newer))
                );
                let (b1, b_view) = visit(&dispatch, &mut events, Some(&a1), &b_handle, &b).await;
                assert_eq!(b_view.draft.text, "B before editing");
                assert!(dispatch.foreground(
                    &b1.activation,
                    Command::Edit(b_view.epoch, room(), edit(&b_view, B_DRAFT),)
                ));

                let returning_a = if let Some(denied) = denied {
                    denied.release();
                    // A write to the socket is insufficient. Wait for A's actual
                    // worker to retire its exact handle while B stays selected.
                    timeout(WAIT, async {
                        while FakeCatalog.load(&old_a).unwrap().is_some() {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await
                    .expect("old A handle did not expire after the held 401");
                    assert_eq!(
                        FakeCatalog.index().unwrap().active.as_ref(),
                        Some(&b_handle)
                    );
                    assert!(FakeCatalog.load(&b_handle).unwrap().is_some());
                    assert!(dispatch.is_foreground(&b1.activation));
                    let renewed = session_handle(1, 2);
                    profile.remember_after_expiry(renewed.clone(), credentials(&a));
                    renewed
                } else {
                    old_a.clone()
                };
                let (a2, a_returned) =
                    visit(&dispatch, &mut events, Some(&b1), &returning_a, &a).await;
                assert_ne!(a1.activation, a2.activation);
                assert_eq!(
                    a1.activation.worker_id() == a2.activation.worker_id(),
                    delayed_ack
                );
                assert_eq!(a_returned.draft.text, A_NEWER);
                assert!(!dispatch.foreground(
                    &a1.activation,
                    Command::Send(a_view.epoch, room(), submitted, vec![],)
                ));
                if let Some(ack) = ack {
                    assert!(!a_returned.channel_delivery.attempt.is_empty());
                    assert_eq!(store(&returning_a, &a).pending_sends().unwrap().len(), 1);
                    ack.release();
                    let acknowledged = snapshot(&mut events, &a2, |view| {
                        view.channel_delivery.attempt.is_empty()
                    })
                    .await;
                    assert_eq!(acknowledged.draft.text, A_NEWER);
                    assert!(store(&returning_a, &a).pending_sends().unwrap().is_empty());
                    a.reveal_acked_post();
                }

                if let Some((mut controller, denied)) = stale_resume {
                    let selection = FakeCatalog.index().unwrap();
                    assert_eq!(selection.active.as_ref(), Some(&returning_a));
                    assert!(FakeCatalog.load(&old_a).unwrap().is_none());
                    denied.release();
                    CALLS
                        .scope(Default::default(), async {
                            finish(&mut controller).await;
                            CALLS.with(|calls| {
                                assert_eq!(&*calls.borrow(), &["forget exact handle"]);
                            });
                        })
                        .await;
                    assert_eq!(
                        store(&returning_a, &a).try_draft(SAME_ROOM, None).unwrap(),
                        A_NEWER
                    );
                    let rejected = controller.snapshot();
                    assert!(!rejected.signed_in);
                    assert!(rejected.error.contains("expired"));
                    let after = FakeCatalog.index().unwrap();
                    assert_eq!(after.active, selection.active);
                    assert_eq!(after.active_revision, selection.active_revision);
                    assert!(FakeCatalog.load(&returning_a).unwrap().is_some());
                    assert!(FakeCatalog.load(&b_handle).unwrap().is_some());
                    assert!(dispatch.is_foreground(&a2.activation));

                    // Request a fresh snapshot without editing or reloading the draft.
                    let marker = "A2 observed after stale resume rejection";
                    assert!(dispatch.foreground(
                        &a2.activation,
                        Command::Notice(a_returned.epoch, marker.into()),
                    ));
                    let live = snapshot(&mut events, &a2, |view| view.error.contains(marker)).await;
                    assert_eq!(live.epoch, a_returned.epoch);
                    assert_eq!(live.draft.text, A_NEWER);
                }
                let (_, b_returned) = visit(&dispatch, &mut events, Some(&a2), &b_handle, &b).await;
                assert_eq!(b_returned.draft.text, B_DRAFT);
                assert!(dispatch.check_drafts().await);
                assert!(dispatch.stop(ExitMode::Save).await);
                assert!(task.await.unwrap().is_none());
                let a_store = store(&returning_a, &a);
                assert!(a_store.pending_sends().unwrap().is_empty());
                assert_drafts(&a_store, &store(&b_handle, &b), &b_pending);

                let left = Client::resume(&a.origin, a.token).await.unwrap();
                let right = Client::resume(&b.origin, b.token).await.unwrap();
                let committed = left.posts(SAME_ROOM).await.unwrap();
                assert_eq!(committed.len(), 1);
                assert_eq!(committed[0].body, ORIGINAL);
                assert!(right.posts(SAME_ROOM).await.unwrap().is_empty());
            })
            .await;
        a.finish_and_assert_posts(&[ORIGINAL]).await;
        b.finish_and_assert_posts(&[]).await;
    })
    .await
    .expect("account switch regression timed out");
}
