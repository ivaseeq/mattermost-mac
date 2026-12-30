use super::*;
use crate::{AppearanceSettings, Postroom, controller::ClientSlot};

#[test]
fn custom_status_preserves_existing_emoji_and_absolute_expiry_and_counts_unicode() {
    let now = "2026-12-13T07:00:00Z".parse::<DateTime<Utc>>().unwrap();
    let prior = CustomStatus {
        emoji: "org_emoji".into(),
        text: "На встрече".into(),
        duration: "today".into(),
        expires_at: Some("2026-12-13T19:00:00Z".into()),
    };
    assert_eq!(emoji_label(&prior.emoji), ":org_emoji:");
    let mut edit = Draft::from_status(Some(&prior));
    edit.text = "я".repeat(100);
    let desired = edit.prepare(Some(&prior), now).unwrap();
    assert_eq!(desired.emoji, prior.emoji);
    assert_eq!(desired.expires_at, prior.expires_at);
    assert_eq!(desired.duration, "today");
    assert!(matches!(
        Draft {
            emoji: "calendar".into(),
            text: "я".repeat(101),
            duration: "".into()
        }
        .prepare(None, now),
        Err("text")
    ));
    let timed = Draft {
        emoji: "calendar".into(),
        text: "".into(),
        duration: "thirty_minutes".into(),
    }
    .prepare(None, now)
    .unwrap();
    assert_eq!(timed.expires_at.as_deref(), Some("2026-12-13T07:30:00Z"));
    assert!(matches!(
        Draft::from_status(Some(&timed)).prepare(Some(&timed), now + Duration::hours(1)),
        Err("expiry")
    ));
}

#[test]
fn external_custom_status_change_keeps_draft_but_blocks_stale_save_and_clear() {
    i_slint_backend_testing::init_no_event_loop();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let ui = Postroom::new().unwrap();
    let panel = super::super::wire(&ui, runtime.handle().clone(), ClientSlot::default(), || {
        Some(1)
    });
    let global = ui.global::<Availability>();
    global.set_visible(true);
    global.set_custom_mode(true);
    let snapshot = |text: &str| CustomStatusSnapshot {
        enabled: true,
        current: Some(CustomStatus {
            emoji: "calendar".into(),
            text: text.into(),
            duration: "".into(),
            expires_at: None,
        }),
    };
    panel.finish_custom(
        &global,
        Request::Read(Read::Reload),
        Ok(Reply::Read(snapshot("old"))),
        false,
    );
    global.set_custom_text("my draft".into());
    panel.finish_custom(
        &global,
        Request::Read(Read::Live),
        Ok(Reply::Read(snapshot("another client"))),
        false,
    );
    assert_eq!(global.get_custom_text(), "my draft");
    assert_eq!(global.get_custom_current_text(), "another client");
    assert_eq!(global.get_custom_feedback(), "changed");
    assert!(!global.get_custom_editable());
    global.invoke_save_custom();
    global.invoke_clear_custom();
    assert!(panel.state.borrow().job.is_none());
    panel.finish_custom(
        &global,
        Request::Read(Read::Reload),
        Ok(Reply::Read(snapshot("another client"))),
        false,
    );
    assert!(global.get_custom_editable());
    assert_eq!(global.get_custom_text(), "another client");
    global.set_custom_text("my explicit update".into());
    panel.finish_custom(
        &global,
        Request::Write {
            expected: snapshot("another client"),
            desired: snapshot("my explicit update").current,
        },
        Ok(Reply::Write(CustomStatusUpdate::Readback(snapshot(
            "concurrent winner",
        )))),
        false,
    );
    assert_eq!(global.get_custom_current_text(), "concurrent winner");
    assert_eq!(global.get_custom_text(), "my explicit update");
    assert_eq!(global.get_custom_feedback(), "unconfirmed");
    assert!(!global.get_custom_editable());
    global.invoke_close();
    assert!(global.get_custom_text().is_empty());
    assert!(global.get_custom_current_text().is_empty());
}

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for workspace custom status controls"]
fn compact_custom_status_keeps_keyboard_focus_inside_the_status_panel() {
    use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
    use slint::{
        PhysicalSize, SharedString,
        platform::{Key, WindowEvent},
    };
    use std::{cell::Cell, time::Duration};

    i_slint_backend_testing::init_no_event_loop();
    for theme in ["light", "dark"] {
        let ui = Postroom::new().unwrap();
        slint::select_bundled_translation("en").unwrap();
        ui.window().set_size(PhysicalSize::new(640, 500));
        ui.set_signed_in(true);
        ui.set_account_label("Fixture".into());
        ui.global::<AppearanceSettings>().set_theme(theme.into());
        ui.show().unwrap();
        ui.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        let global = ui.global::<Availability>();
        let weak = ui.as_weak();
        global.on_open(move || {
            let ui = weak.upgrade().unwrap();
            let global = ui.global::<Availability>();
            global.set_visible(true);
            global.set_current("online".into());
        });
        let weak = ui.as_weak();
        global.on_open_custom(move || {
            let ui = weak.upgrade().unwrap();
            let global = ui.global::<Availability>();
            global.set_custom_mode(true);
            global.set_custom_available(true);
            global.set_custom_editable(true);
            global.set_custom_loaded(true);
            global.set_custom_has_expiry(true);
            global.set_custom_duration("one_hour".into());
        });
        let weak = ui.as_weak();
        global.on_back_from_custom(move || {
            let ui = weak.upgrade().unwrap();
            let global = ui.global::<Availability>();
            global.set_custom_mode(false);
            global.set_custom_return_focus(true);
        });
        let saved = Rc::new(Cell::new(0));
        let count = saved.clone();
        global.on_save_custom(move || count.set(count.get() + 1));
        let frame = || mock_elapsed_time(Duration::from_millis(35));
        let button = |label: &str| {
            ElementHandle::find_by_accessible_label(&ui, label)
                .find(|item| item.accessible_role() == Some(AccessibleRole::Button))
                .unwrap_or_else(|| panic!("missing {label}"))
        };
        let press = |text: &str| {
            ui.window()
                .dispatch_event(WindowEvent::KeyPressed { text: text.into() });
            ui.window()
                .dispatch_event(WindowEvent::KeyReleased { text: text.into() });
            frame();
        };
        let focused = || {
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
        button("Workspace menu").invoke_accessible_default_action();
        frame();
        button("Change availability for Fixture").invoke_accessible_default_action();
        frame();
        button("Edit custom status").invoke_accessible_default_action();
        frame();
        frame();
        assert_eq!(focused(), "Back to availability");
        press("\t");
        assert_eq!(focused(), "Status message");
        press("я");
        assert_eq!(global.get_custom_text(), "я");
        assert_eq!(saved.get(), 0);
        // The form's Tab order still reaches expiry after the emoji choices.
        for _ in 0..5 {
            press("\t");
        }
        assert_eq!(focused(), "Change expiry. Current choice: 1 hour");
        press("\n");
        assert_eq!(focused(), "1 hour");
        assert_eq!(button("1 hour").accessible_checked(), Some(true));
        for label in [
            "Until cleared",
            "30 minutes",
            "1 hour",
            "4 hours",
            "Keep expiry",
            "Cancel",
        ] {
            let option = button(label);
            let position = option.absolute_position();
            let size = option.size();
            assert!(position.x >= 0. && position.x + size.width <= 640.);
            assert!(position.y >= 0. && position.y + size.height <= 500.);
        }
        let down = SharedString::from(Key::DownArrow);
        press(down.as_str());
        assert_eq!(focused(), "4 hours");
        assert_eq!(button("4 hours").accessible_checked(), Some(false));
        assert_eq!(global.get_custom_duration(), "one_hour");
        // A held Escape cancels only the picker and leaves the form open.
        ui.window().dispatch_event(WindowEvent::KeyPressed {
            text: Key::Escape.into(),
        });
        frame();
        ui.window().dispatch_event(WindowEvent::KeyPressRepeated {
            text: Key::Escape.into(),
        });
        frame();
        ui.window().dispatch_event(WindowEvent::KeyReleased {
            text: Key::Escape.into(),
        });
        assert!(global.get_custom_mode());
        assert_eq!(focused(), "Change expiry. Current choice: 1 hour");
        assert_eq!(global.get_custom_duration(), "one_hour");

        press("\n");
        assert_eq!(focused(), "1 hour");
        press(down.as_str());
        press("\n");
        assert_eq!(global.get_custom_duration(), "four_hours");
        assert_eq!(focused(), "Change expiry. Current choice: 4 hours");
        assert_eq!(global.get_custom_text(), "я");
        assert_eq!(saved.get(), 0);

        global.set_custom_expired(true);
        press("\n");
        assert_eq!(focused(), "4 hours");
        assert_eq!(button("4 hours").accessible_checked(), Some(true));
        assert!(
            ElementHandle::find_by_accessible_label(&ui, "Keep expiry")
                .next()
                .is_none()
        );
        press(down.as_str());
        assert_eq!(focused(), "Until cleared");
        press("\u{1b}");
        assert_eq!(global.get_custom_duration(), "four_hours");
        for _ in 0..10 {
            press("\t");
            if focused() == "Save custom status" {
                break;
            }
        }
        assert_eq!(focused(), "Save custom status");
        let save = button("Save custom status");
        assert!(save.absolute_position().y + save.size().height <= 500.);
        press("\n");
        assert_eq!(saved.get(), 1);
        assert_eq!(global.get_current(), "online");
        press("\u{1b}");
        frame();
        assert!(!global.get_custom_mode());
        assert_eq!(focused(), "Edit custom status");
        ui.hide().unwrap();
    }
}
