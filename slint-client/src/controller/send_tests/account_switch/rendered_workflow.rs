#[path = "rendered_workflow_callbacks.rs"]
mod callbacks;

use super::{
    A_NEWER, B_DRAFT, Catalog, Event, ExitMode, FakeCatalog, ForegroundPorts, ORIGINAL, SAME_ROOM,
    Server, SharedProfile, WAIT, account_dispatch, credentials, session_handle, store, visit,
};
use crate::{
    Accounts, ManagedAccounts, ManagedWorkspace, Postroom, apply_managed_event, login_form,
    shutdown, wire_managed_add, wire_managed_switch,
};
use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
use local_state::SavedSession;
use slint::{
    ComponentHandle, Model, PhysicalSize, SharedString,
    platform::{Key, PointerEventButton, WindowEvent},
};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};
use tokio::time::timeout;

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered controls"]
fn rendered_send_survives_account_switch_and_late_ack() {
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
        let result = timeout(WAIT * 6, exercise(&handle)).await;
        finished.set(result.is_ok());
        slint::quit_event_loop().unwrap();
    })
    .unwrap();
    slint::run_event_loop_until_quit().unwrap();
    assert!(
        completed.get(),
        "the rendered Send and Switch workflow timed out"
    );
}

async fn exercise(runtime: &tokio::runtime::Handle) {
    let a = Server::start_named("rendered-switch-a-token", "alpha").await;
    let b = Server::start_named("rendered-switch-b-token", "beta").await;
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
            let (dispatch, mut events, task) =
                account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                    ForegroundPorts::default()
                });
            let (a1, view) = visit(&dispatch, &mut events, None, &a_handle, &a).await;
            let ui = Postroom::new().unwrap();
            slint::select_bundled_translation("en").unwrap();
            ui.window().set_size(PhysicalSize::new(1180, 740));
            ui.show().unwrap();
            ui.window()
                .dispatch_event(WindowEvent::WindowActiveChanged(true));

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
            login_form::wire_managed(&ui, runtime, dispatch.clone(), list.login.clone());
            wire_managed_add(
                &ui,
                runtime,
                dispatch.clone(),
                workspace.clone(),
                list.clone(),
            );
            wire_managed_switch(&ui, dispatch.clone(), workspace.clone(), list.clone());
            let render = |event| {
                assert!(
                    !matches!(&event, Event::Failed(_)),
                    "account workflow failed"
                );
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
            // Only initial activation comes from the test fixture.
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
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for {reason}"));
            };
            let editor_ready = |server: &Server| {
                ui.get_signed_in()
                    && !ui.get_busy()
                    && ui.get_selected_room().as_str() == SAME_ROOM
                    && ui.get_server_address().as_str() == server.origin
            };
            let ready =
                |server: &Server| editor_ready(server) && !ui.global::<Accounts>().get_busy();
            pump("A's workspace and Add offer", &|| {
                editor_ready(&a) && ui.global::<Accounts>().get_can_add()
            })
            .await;

            let a_label = format!("alpha · @alpha · {}", a.origin);
            let b_label = format!("beta · @beta · {}", b.origin);
            write_message(&ui, ORIGINAL);
            open_accounts(&ui);
            account_action(&ui, "Add account");
            crate::wait_for_add_form(&ui).await;
            assert!(ui.get_account_add_open());
            activate(&ui, "Back to accounts");
            assert!(ui.get_accounts_open() && !ui.get_account_add_open());
            assert!(dispatch.is_foreground(&a1.activation));
            assert_eq!(
                FakeCatalog.index().unwrap().profiles.as_slice(),
                std::slice::from_ref(&a_handle)
            );

            account_action(&ui, "Add account");
            crate::wait_for_add_form(&ui).await;
            assert!(ui.get_account_add_open());
            let mut login = b.hold_next_login();
            for input in [b.origin.as_str(), "fixture", "synthetic-password"] {
                press(&ui, input.into());
                press(&ui, "\n".into());
                frame();
            }
            login.arrived().await;
            assert!(ui.get_account_add_busy());
            assert!(dispatch.is_foreground(&a1.activation));
            login.release();
            pump("B after Add", &|| ready(&b)).await;
            assert!(!ui.get_accounts_open());
            assert!(ui.get_draft().is_empty());
            assert_eq!(
                FakeCatalog.index().unwrap().active.as_ref(),
                Some(&b_handle)
            );
            activate(&ui, &a_label);
            pump("A's restored editor after Add", &|| ready(&a)).await;
            assert_eq!(ui.get_draft().as_str(), ORIGINAL);

            let sending_activation = workspace
                .borrow()
                .as_ref()
                .unwrap()
                .foreground
                .activation
                .clone();
            assert_eq!(sending_activation.worker_id(), a1.activation.worker_id());
            let mut ack = a.hold_next_ack();
            activate(&ui, "Send");
            ack.arrived().await;
            a.assert_posts(&[ORIGINAL]);
            b.assert_posts(&[]);
            pump("A's pending delivery", &|| {
                !ui.get_channel_delivery().attempt.is_empty()
            })
            .await;
            write_message(&ui, A_NEWER);
            open_accounts(&ui);
            account_action(&ui, &b_label);
            account_action(&ui, "Switch");
            pump("B after Accounts → Switch", &|| ready(&b)).await;
            if ui.get_accounts_open() {
                activate(&ui, "Close accounts");
            }
            assert!(ui.get_draft().is_empty());
            assert!(ui.get_channel_delivery().attempt.is_empty());
            write_message(&ui, B_DRAFT);

            let b_row = || {
                ui.global::<Accounts>()
                    .get_rows()
                    .iter()
                    .find(|row| row.server.as_str() == b.origin)
                    .unwrap()
            };
            let old_b_key = b_row().key;
            // Foreground and Busy(false) both request a pair refresh. Gate
            // these publications by visit, before either can start a read.
            let (held, mut refreshes) = tokio::sync::mpsc::unbounded_channel();
            let returning = a_handle.clone();
            let previous = sending_activation.clone();
            list.refresh_gate.replace(Some(Box::new(move |refresh| {
                let activation = refresh.activation.as_ref()?;
                if refresh.active.as_ref() != Some(&returning) || activation == &previous {
                    return None;
                }
                let (release, wait) = tokio::sync::oneshot::channel();
                held.send((activation.clone(), refresh.publication, release))
                    .unwrap();
                Some(wait)
            })));
            activate(&ui, &a_label);
            pump("A's editor with both Accounts reads held", &|| {
                editor_ready(&a) && refreshes.len() == 2
            })
            .await;
            let (first_visit, first_publication, first_refresh) = refreshes.try_recv().unwrap();
            let (latest_visit, latest_publication, latest_refresh) = refreshes.try_recv().unwrap();
            assert!(first_publication < latest_publication);
            assert_eq!(list.publication.get(), latest_publication);
            assert!(ui.global::<Accounts>().get_busy());
            {
                let current = workspace.borrow();
                let activation = &current.as_ref().unwrap().foreground.activation;
                assert_ne!(activation, &sending_activation);
                assert_eq!(activation.worker_id(), sending_activation.worker_id());
                assert_eq!(&first_visit, activation);
                assert_eq!(&latest_visit, activation);
            }
            assert_eq!(ui.get_draft().as_str(), A_NEWER);
            assert!(!ui.get_channel_delivery().attempt.is_empty());
            open_accounts(&ui);
            assert_eq!(b_row().key, old_b_key);
            let stale_b = account_button(&ui, &b_label).expect("previous B row remains visible");
            assert_eq!(stale_b.accessible_enabled(), Some(false));
            stale_b.invoke_accessible_default_action();
            frame();
            assert!(account_button(&ui, "Switch").is_none());

            list.refresh_gate.replace(None);
            first_refresh.send(()).unwrap();
            latest_refresh.send(()).unwrap();
            pump("A's verified Accounts pair", &|| ready(&a)).await;
            assert_ne!(b_row().key, old_b_key);
            assert!(account_button(&ui, "Switch").is_none());
            account_action(&ui, &b_label);
            assert_eq!(
                account_button(&ui, "Switch").unwrap().accessible_enabled(),
                Some(true)
            );
            ack.release();
            pump("A's applied ACK", &|| {
                ui.get_channel_delivery().attempt.is_empty()
            })
            .await;
            assert_eq!(ui.get_draft().as_str(), A_NEWER);
            assert!(store(&a_handle, &a).pending_sends().unwrap().is_empty());
            a.reveal_acked_post();

            account_action(&ui, "Switch");
            pump("B's editor after A's ACK", &|| ready(&b)).await;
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
            ui.hide().unwrap();
        })
        .await;
    a.finish_and_assert_posts(&[ORIGINAL]).await;
    b.finish_and_assert_posts(&[]).await;
}

fn frame() {
    mock_elapsed_time(Duration::from_millis(35));
}

fn control(ui: &Postroom, label: &str, role: AccessibleRole) -> ElementHandle {
    ElementHandle::find_by_accessible_label(ui, label)
        .find(|element| element.accessible_role() == Some(role))
        .unwrap_or_else(|| panic!("missing visible control {label}"))
}

fn activate(ui: &Postroom, label: &str) {
    let button = control(ui, label, AccessibleRole::Button);
    assert_eq!(button.accessible_enabled(), Some(true), "{label}");
    button.invoke_accessible_default_action();
    frame();
}

fn open_accounts(ui: &Postroom) {
    let focused_label = || {
        i_slint_core::window::WindowInner::from_pub(ui.window())
            .focus_item
            .borrow()
            .upgrade()
            .and_then(|item| {
                item.accessible_string_property(
                    i_slint_core::accessibility::AccessibleStringProperty::Label,
                )
            })
            .unwrap_or_default()
    };
    assert!(!ui.get_accounts_open());
    activate(ui, "Workspace menu");
    for _ in 0..8 {
        if focused_label() == "Drafts" {
            break;
        }
        frame();
    }
    assert_eq!(
        focused_label(),
        "Drafts",
        "Workspace menu did not take focus"
    );
    // The sign-in surface has another button named Accounts…. Navigate
    // from the actual popup so Return acts on its focused menu item.
    for _ in 0..16 {
        if focused_label() == "Accounts…" {
            break;
        }
        press(ui, Key::DownArrow.into());
        frame();
    }
    assert_eq!(focused_label(), "Accounts…");
    press(ui, Key::Return.into());
    for _ in 0..8 {
        frame();
        if ui.get_accounts_open() && focused_label() == "Close accounts" {
            break;
        }
    }
    assert!(ui.get_accounts_open(), "Workspace → Accounts did not open");
    assert_eq!(focused_label(), "Close accounts");
}

fn account_button(ui: &Postroom, label: &str) -> Option<ElementHandle> {
    let pane = control(ui, "Accounts", AccessibleRole::Groupbox);
    pane.query_descendants()
        .match_accessible_label(label)
        .find_all()
        .into_iter()
        .find(|element| element.accessible_role() == Some(AccessibleRole::Button))
}

fn account_action(ui: &Postroom, label: &str) {
    let button =
        account_button(ui, label).unwrap_or_else(|| panic!("missing Accounts control {label}"));
    assert_eq!(button.accessible_enabled(), Some(true), "{label}");
    button.invoke_accessible_default_action();
    frame();
}

fn press(ui: &Postroom, text: SharedString) {
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
}

fn write_message(ui: &Postroom, text: &str) {
    let previous = ui.get_draft();
    control(ui, "Message", AccessibleRole::TextInput).mock_single_click(PointerEventButton::Left);
    frame();
    if !previous.is_empty() {
        press(ui, Key::End.into());
        for _ in previous.chars() {
            press(ui, Key::Backspace.into());
        }
    }
    press(ui, text.into());
    frame();
    assert_eq!(ui.get_draft().as_str(), text);
}
