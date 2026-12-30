use crate::{AccountRow, Accounts, AppearanceSettings, Postroom};
use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
use i_slint_core::input::{InternalKeyEvent, KeyEventType};
use slint::{
    ComponentHandle, ModelRc, PhysicalSize, VecModel,
    platform::{Key, PointerEventButton, WindowEvent},
};
use std::{cell::RefCell, rc::Rc, time::Duration};

#[test]
fn opening_accounts_discards_the_reader_sample_before_the_next_tick() {
    use crate::{VisibleRoom, wire_accounts_read_visibility, workspace::Selection};
    use std::sync::{Arc, Mutex};
    use tokio::time::Instant;

    i_slint_backend_testing::init_no_event_loop();
    let ui = Postroom::new().unwrap();
    ui.window().set_size(PhysicalSize::new(640, 500));
    ui.show().unwrap();
    ui.set_signed_in(true);
    mock_elapsed_time(Duration::from_millis(35));
    let now = Instant::now();
    let visibility = Arc::new(Mutex::new(Some(VisibleRoom {
        epoch: 1,
        intent: 1,
        selection: Selection {
            team: "team".into(),
            room: Some("room".into()),
            ..Default::default()
        },
        latest_post: "post".into(),
        since: now - Duration::from_secs(1),
        sampled: now,
    })));
    wire_accounts_read_visibility(&ui, &visibility, || {});

    ui.set_busy(true);
    ui.invoke_open_accounts();
    assert!(!ui.get_accounts_open());
    assert!(visibility.lock().unwrap().is_some());

    ui.set_busy(false);
    ui.invoke_open_accounts();
    assert!(ui.get_accounts_open());
    assert!(visibility.lock().unwrap().is_none());
    assert!(!ui.get_channel_readable());
    assert!(!ui.get_notification_thread_readable());
    ui.hide().unwrap();
}

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for account labels and focus"]
fn account_manager_uses_keys_and_requires_explicit_actions() {
    i_slint_backend_testing::init_no_event_loop();
    for theme in ["light", "dark"] {
        let ui = Postroom::new().unwrap();
        slint::select_bundled_translation("en").unwrap();
        ui.window().set_size(PhysicalSize::new(640, 500));
        ui.global::<AppearanceSettings>().set_theme(theme.into());
        ui.show().unwrap();
        ui.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        let accounts = ui.global::<Accounts>();
        let alias = "Северная транспортная линия ".repeat(5);
        let server = |suffix: &str| {
            format!(
                "https://{}.{}.{suffix}.example",
                "x".repeat(55),
                "y".repeat(55)
            )
        };
        let server_a = server("a");
        let server_b = server("b");
        let active = AccountRow {
            key: "key-a".into(),
            label: alias.as_str().into(),
            alias: alias.as_str().into(),
            login: "sam".into(),
            server: server_a.as_str().into(),
            state: "online".into(),
            active: true,
            remembered: true,
            ..Default::default()
        };
        let other = AccountRow {
            key: "key-b".into(),
            label: alias.as_str().into(),
            alias: alias.as_str().into(),
            login: "sam".into(),
            server: server_b.as_str().into(),
            state: "expired".into(),
            remembered: true,
            ..Default::default()
        };
        let replace_rows = |rows| accounts.set_rows(ModelRc::new(VecModel::from(rows)));
        replace_rows(vec![active.clone(), other.clone()]);
        let calls = Rc::new(RefCell::new(Vec::new()));
        let observed = calls.clone();
        accounts.on_switch_account(move |key| observed.borrow_mut().push(format!("switch:{key}")));
        let observed = calls.clone();
        accounts.on_sign_out_account(move |key| observed.borrow_mut().push(format!("out:{key}")));
        let observed = calls.clone();
        accounts.on_move_account(move |key, direction| {
            observed
                .borrow_mut()
                .push(format!("move:{key}:{direction}"));
        });
        let observed = calls.clone();
        accounts.on_cancel_add(move || observed.borrow_mut().push("cancel-add".into()));
        let frame = || mock_elapsed_time(Duration::from_millis(35));
        let button = |label: &str| {
            ElementHandle::find_by_accessible_label(&ui, label)
                .find(|element| element.accessible_role() == Some(AccessibleRole::Button))
                .unwrap_or_else(|| panic!("missing {label}"))
        };
        let activate = |label: &str| {
            button(label).invoke_accessible_default_action();
            frame();
        };
        let press = |key: Key| {
            ui.window()
                .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
            ui.window()
                .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
            frame();
        };
        let focus = || {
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

        activate("Accounts…");
        frame();
        assert!(ui.get_accounts_open());
        assert_eq!(focus(), "Close accounts");
        assert!(
            button(&format!("{alias} · @sam · {server_a}"))
                .size()
                .height
                > 0.
        );
        activate(&format!("{alias} · @sam · {server_a}"));
        assert_eq!(button("Move down").accessible_enabled(), Some(false));
        activate(&format!("{alias} · @sam · {server_b}"));
        for label in ["Add account", "Sign in…", "Rename", "Move up", "Sign out"] {
            assert_eq!(button(label).accessible_enabled(), Some(false), "{label}");
            activate(label);
            assert!(ui.get_accounts_open(), "{label}");
        }
        assert!(calls.borrow().is_empty());
        accounts.set_management_enabled(true);
        frame();
        let switch = button("Switch");
        assert!(switch.absolute_position().y + switch.size().height <= 500.);
        switch.invoke_accessible_default_action();
        assert!(calls.borrow().is_empty(), "expired account resumed");
        activate("Move up");
        assert_eq!(&*calls.borrow(), &["move:key-b:-1"]);
        button("Sign out").invoke_accessible_default_action();
        assert_eq!(focus(), "Cancel");
        press(Key::Return);
        assert_eq!(focus(), "Sign out");
        assert_eq!(&*calls.borrow(), &["move:key-b:-1"]);
        activate("Sign out");
        assert_eq!(focus(), "Cancel");
        let address = ElementHandle::find_by_accessible_label(&ui, "Account address")
            .find(|item| item.accessible_role() == Some(AccessibleRole::TextInput))
            .expect("full account address is still available during confirmation");
        let position = address.absolute_position();
        let size = address.size();
        assert!(position.x >= 0. && position.x + size.width <= 640.);
        assert!(position.y >= 0. && position.y + size.height <= 500.);
        address.mock_single_click(PointerEventButton::Left);
        frame();
        let window = i_slint_core::window::WindowInner::from_pub(ui.window());
        let address = window
            .focus_item
            .borrow()
            .upgrade()
            .unwrap()
            .downcast::<i_slint_core::items::TextInput>()
            .unwrap();
        assert_eq!(
            i_slint_core::items::TextInput::FIELD_OFFSETS
                .text()
                .apply_pin(address.as_pin_ref())
                .get()
                .as_str(),
            format!("@sam · {server_b}").as_str()
        );
        press(Key::Escape);
        assert!(ui.get_accounts_open());
        assert_eq!(focus(), "Sign out");
        assert_eq!(calls.borrow().len(), 1);

        replace_rows(vec![other.clone(), active.clone()]);
        frame();
        activate(&format!("{alias} · @sam · {server_b}"));
        activate("Sign out");
        let replacement = AccountRow {
            key: "key-replacement".into(),
            ..other
        };
        replace_rows(vec![replacement, active]);
        frame();
        assert!(
            ElementHandle::find_by_accessible_label(&ui, "Confirm sign out")
                .next()
                .is_none()
        );
        press(Key::Return);
        assert_eq!(&*calls.borrow(), &["move:key-b:-1"]);
        assert!(ui.get_accounts_open());
        activate(&format!("{alias} · @sam · {server_b}"));
        activate("Sign out");
        activate("Confirm sign out");
        assert_eq!(&*calls.borrow(), &["move:key-b:-1", "out:key-replacement"]);
        press(Key::Escape);
        assert!(!ui.get_accounts_open());
        assert_eq!(focus(), "Accounts…");

        accounts.set_adding(true);
        activate("Back to accounts");
        assert_eq!(calls.borrow().last().unwrap(), "cancel-add");

        accounts.set_adding(false);
        let open_workspace_accounts = || {
            activate("Workspace menu");
            for _ in 0..8 {
                if focus() == "Drafts" {
                    break;
                }
                frame();
            }
            assert_eq!(focus(), "Drafts", "Workspace menu did not take focus");
            // Navigate the menu itself. The hidden sign-in view has a button
            // with the same accessible label.
            for _ in 0..16 {
                if focus() == "Accounts…" {
                    break;
                }
                press(Key::DownArrow);
            }
            assert_eq!(focus(), "Accounts…");
            press(Key::Return);
            // The window opens Accounts after the menu is dismissed.
            for _ in 0..8 {
                if ui.get_accounts_open() && focus() == "Close accounts" {
                    break;
                }
                frame();
            }
            assert!(ui.get_accounts_open(), "Workspace → Accounts did not open");
            assert_eq!(focus(), "Close accounts");
        };

        ui.set_signed_in(true);
        frame();
        open_workspace_accounts();
        frame();
        assert!(ui.get_accounts_open());
        assert_eq!(focus(), "Close accounts");
        assert!(!ui.get_channel_readable());
        assert!(!ui.get_notification_thread_readable());
        press(Key::Escape);
        assert_eq!(focus(), "Workspace menu");

        open_workspace_accounts();
        activate(&format!("{alias} · @sam · {server_a}"));
        activate("Rename");
        frame();
        assert_eq!(focus(), "Local account name");
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: "x".into() });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: "x".into() });
        let focused_text = || {
            let input = window
                .focus_item
                .borrow()
                .upgrade()
                .unwrap()
                .downcast::<i_slint_core::items::TextInput>()
                .unwrap();
            i_slint_core::items::TextInput::FIELD_OFFSETS
                .text()
                .apply_pin(input.as_pin_ref())
                .get()
        };
        let edited = focused_text();
        assert!(edited.as_str().contains('x'));
        ui.invoke_warn_before_quit();
        frame();
        assert!(ui.get_exit_warning_open());
        assert!(ui.get_accounts_open());
        assert_eq!(focus(), "Keep editing");
        activate("Keep editing");
        assert!(!ui.get_exit_warning_open());
        assert!(ui.get_accounts_open());
        assert_eq!(focus(), "Local account name");
        assert_eq!(focused_text(), edited);
        press(Key::Escape);
        assert_eq!(focus(), "Rename");
        press(Key::Escape);
        assert!(!ui.get_accounts_open());
        assert_eq!(focus(), "Workspace menu");

        calls.borrow_mut().clear();
        accounts.set_management_enabled(false);
        open_workspace_accounts();
        assert_eq!(button("Add account").accessible_enabled(), Some(false));
        let close_accounts = button("Close accounts");
        accounts.set_busy(true);
        accounts.set_can_add(true);
        accounts.set_workspace_ready(true);
        let weak = ui.as_weak();
        accounts.on_add_account(move || {
            let ui = weak.unwrap();
            assert!(ui.get_signed_in());
            ui.global::<Accounts>().set_adding(true);
        });
        let weak = ui.as_weak();
        accounts.on_cancel_add(move || {
            let ui = weak.unwrap();
            assert!(ui.get_account_add_open());
            ui.set_account_add_error("".into());
            ui.set_account_add_mfa_required(false);
            ui.global::<Accounts>().set_adding(false);
        });
        ui.set_selected_team("team-a".into());
        ui.set_selected_room("room-a".into());
        ui.set_draft("Draft in A".into());
        frame();
        assert_eq!(button("Add account").accessible_enabled(), Some(true));
        let source = format!("{alias} · @sam · {server_a}");
        activate(&source);
        assert_eq!(button(&source).accessible_checked(), Some(true));
        activate("Add account");
        assert!(ui.get_account_add_open());
        assert!(ui.get_signed_in());
        assert_eq!(focus(), "Server address");
        let type_text = |text: &str| {
            for character in text.chars() {
                ui.window().dispatch_event(WindowEvent::KeyPressed {
                    text: character.to_string().into(),
                });
            }
            frame();
        };
        type_text("http://127.0.0.1:8080");
        close_accounts.invoke_accessible_default_action();
        frame();
        assert!(ui.get_account_add_open());
        assert_eq!(focus(), "Server address");
        assert_eq!(focused_text(), "http://127.0.0.1:8080");
        press(Key::Return);
        assert_eq!(focus(), "Username or email");
        ui.window()
            .dispatch_event(WindowEvent::internal(InternalKeyEvent {
                event_type: KeyEventType::UpdateComposition,
                preedit_text: "にほ".into(),
                ..Default::default()
            }));
        let username = window
            .focus_item
            .borrow()
            .upgrade()
            .unwrap()
            .downcast::<i_slint_core::items::TextInput>()
            .unwrap();
        assert_eq!(
            i_slint_core::items::TextInput::FIELD_OFFSETS
                .preedit_text()
                .apply_pin(username.as_pin_ref())
                .get()
                .as_str(),
            "にほ"
        );
        press(Key::Escape);
        assert!(ui.get_account_add_open());
        assert_eq!(focus(), "Username or email");

        let codes = Rc::new(RefCell::new(Vec::new()));
        let submitted = codes.clone();
        ui.on_verify_code(move |code| submitted.borrow_mut().push(code));
        ui.set_account_add_mfa_required(true);
        frame();
        assert_eq!(focus(), "Verification code");
        type_text("01");
        press(Key::Return);
        assert_eq!(focused_text(), "01");
        assert!(codes.borrow().is_empty());
        type_text("2345");
        press(Key::Return);
        assert_eq!(codes.borrow().len(), 1);
        assert_eq!(codes.borrow()[0].as_str(), "012345");
        type_text("  012345  ");
        press(Key::Return);
        assert_eq!(codes.borrow().len(), 2);
        assert_eq!(codes.borrow()[1].as_str(), "012345");
        type_text("012 345");
        press(Key::Return);
        assert_eq!(focused_text(), "012 345");
        assert_eq!(codes.borrow().len(), 2);
        ui.set_account_add_error("The verification code was rejected.".into());
        ui.set_signed_in(false);
        frame();
        assert!(ui.get_account_add_open());
        assert_eq!(focus(), "Verification code");
        ui.set_signed_in(true);
        frame();
        assert_eq!(focus(), "Verification code");
        assert_eq!(
            ui.get_account_add_error(),
            "The verification code was rejected."
        );
        assert!(!ui.get_channel_readable());
        assert!(!ui.get_notification_thread_readable());
        assert!(!ui.get_channel_posting_visible());
        assert!(!ui.get_drop_channel_visible());
        let back = button("Back to accounts");
        assert!(back.absolute_position().y + back.size().height <= 500.);
        for _ in 0..24 {
            if focus() == "Back to accounts" {
                break;
            }
            press(Key::Tab);
        }
        assert_eq!(focus(), "Back to accounts");
        press(Key::Return);
        assert!(!ui.get_account_add_open());
        assert!(ui.get_accounts_open());
        assert_eq!(focus(), "Add account");
        assert_eq!(button(&source).accessible_checked(), Some(true));
        assert!(!ui.get_account_add_mfa_required());
        assert!(ui.get_account_add_error().is_empty());
        assert_eq!(ui.get_draft(), "Draft in A");
        assert_eq!(ui.get_selected_room(), "room-a");
        press(Key::Return);
        assert!(ui.get_account_add_open());
        activate("Back to accounts");
        assert!(!ui.get_account_add_open());
        assert_eq!(focus(), "Add account");
        press(Key::Escape);
        assert!(!ui.get_accounts_open());
        assert_eq!(focus(), "Workspace menu");
        assert!(ui.get_channel_posting_visible());
        assert_eq!(ui.get_selected_team(), "team-a");
        assert_eq!(ui.get_selected_room(), "room-a");
        assert_eq!(ui.get_draft(), "Draft in A");
        accounts.set_busy(false);
        ui.set_selected_team("".into());
        ui.set_selected_room("".into());

        let common = "Shared account name ".repeat(8);
        for (left, right, needs_picker) in [
            ("Same".into(), "Same".into(), true),
            (format!("{common}A"), format!("{common}B"), true),
            ("One".into(), "Two".into(), false),
        ] {
            let a = AccountRow {
                key: "key-a".into(),
                label: left.into(),
                server: server_a.as_str().into(),
                login: "sam".into(),
                state: "online".into(),
                active: true,
                remembered: true,
                ..Default::default()
            };
            let b = AccountRow {
                key: "key-b".into(),
                label: right.as_str().into(),
                server: server_b.as_str().into(),
                login: "sam".into(),
                state: "online".into(),
                remembered: true,
                ..Default::default()
            };
            replace_rows(vec![a.clone(), b.clone()]);
            accounts.set_tabs(ModelRc::new(VecModel::from(vec![a, b])));
            frame();
            activate("Channels");
            let label = format!("{right} · @sam · {server_b}");
            for _ in 0..80 {
                if focus() == label.as_str() {
                    break;
                }
                press(Key::Tab);
            }
            assert_eq!(focus(), label.as_str());
            press(Key::Return);
            assert_eq!(ui.get_accounts_open(), needs_picker);
            if needs_picker {
                assert!(calls.borrow().is_empty());
                assert_eq!(focus(), "Close accounts");
                let manager = ElementHandle::find_by_accessible_label(&ui, "Accounts")
                    .find(|element| element.accessible_role() == Some(AccessibleRole::Groupbox))
                    .unwrap();
                manager
                    .query_descendants()
                    .match_accessible_label(label.as_str())
                    .find_all()
                    .into_iter()
                    .find(|element| element.accessible_role() == Some(AccessibleRole::Button))
                    .unwrap()
                    .invoke_accessible_default_action();
                frame();
                activate("Switch");
                assert_eq!(focus(), label.as_str());
            }
            assert_eq!(&*calls.borrow(), &["switch:key-b"]);
            calls.borrow_mut().clear();
            press(Key::Escape);
            assert_eq!(focus(), "Channels");
        }
        ui.hide().unwrap();
    }
}
