use crate::{AppearanceSettings, Postroom};
use local_state::{AppearancePreferences, AppearanceStore, Density, Language, MessageSize, Theme};
use slint::ComponentHandle;
use tokio::{runtime::Handle, sync::watch, task::JoinHandle};

fn selection(
    mut settings: AppearancePreferences,
    group: &str,
    key: &str,
) -> Option<AppearancePreferences> {
    match (group, key) {
        ("theme", "system") => settings.theme = Theme::System,
        ("theme", "light") => settings.theme = Theme::Light,
        ("theme", "dark") => settings.theme = Theme::Dark,
        ("density", "comfortable") => settings.density = Density::Comfortable,
        ("density", "compact") => settings.density = Density::Compact,
        ("message-size", "small") => settings.message_size = MessageSize::Small,
        ("message-size", "default") => settings.message_size = MessageSize::Default,
        ("message-size", "large") => settings.message_size = MessageSize::Large,
        ("language", "system") => settings.language = Language::System,
        ("language", "english") => settings.language = Language::English,
        ("language", "russian") => settings.language = Language::Russian,
        ("contrast", "system") => settings.high_contrast = None,
        ("contrast", "on") => settings.high_contrast = Some(true),
        ("contrast", "off") => settings.high_contrast = Some(false),
        ("motion", "system") => settings.reduce_motion = None,
        ("motion", "on") => settings.reduce_motion = Some(true),
        ("motion", "off") => settings.reduce_motion = Some(false),
        ("accessibility", "system") => {
            settings.high_contrast = None;
            settings.reduce_motion = None;
        }
        _ => return None,
    }
    Some(settings)
}

const GROUPS: [&str; 6] = [
    "theme",
    "density",
    "message-size",
    "language",
    "contrast",
    "motion",
];

fn read(ui: &Postroom) -> AppearancePreferences {
    let settings = ui.global::<AppearanceSettings>();
    let mut current = AppearancePreferences::default();
    let keys = [
        settings.get_theme(),
        settings.get_density(),
        settings.get_message_size(),
        settings.get_language(),
        settings.get_contrast(),
        settings.get_motion(),
    ];
    for (group, key) in GROUPS.into_iter().zip(keys) {
        current = selection(current, group, key.as_str()).unwrap_or(current);
    }
    current
}

fn override_key(value: Option<bool>) -> slint::SharedString {
    match value {
        Some(true) => "on",
        Some(false) => "off",
        None => "system",
    }
    .into()
}

#[cfg(target_os = "macos")]
fn system_accessibility() -> (bool, bool) {
    use objc2::{
        class, msg_send,
        rc::Retained,
        runtime::{AnyObject, Bool},
    };

    // Called by wire on the UI thread. NSWorkspace exposes these read-only
    // AppKit BOOL properties on every supported version of macOS.
    unsafe {
        let workspace: Retained<AnyObject> = msg_send![class!(NSWorkspace), sharedWorkspace];
        let contrast: Bool = msg_send![&*workspace, accessibilityDisplayShouldIncreaseContrast];
        let motion: Bool = msg_send![&*workspace, accessibilityDisplayShouldReduceMotion];
        (contrast.as_bool(), motion.as_bool())
    }
}

#[cfg(not(target_os = "macos"))]
fn system_accessibility() -> (bool, bool) {
    (false, false)
}

fn language_code(language: Language, locale: Option<&str>) -> &'static str {
    if language == Language::Russian
        || (language == Language::System
            && locale
                .and_then(|value| value.split(['-', '_', '.', '@']).next())
                .is_some_and(|code| code.eq_ignore_ascii_case("ru")))
    {
        "ru"
    } else {
        "en"
    }
}

fn apply(ui: &Postroom, preferences: AppearancePreferences) {
    let settings = ui.global::<AppearanceSettings>();
    settings.set_contrast(override_key(preferences.high_contrast));
    settings.set_motion(override_key(preferences.reduce_motion));
    settings.set_theme(
        match preferences.theme {
            Theme::System => "system",
            Theme::Light => "light",
            Theme::Dark => "dark",
        }
        .into(),
    );
    settings.set_density(
        match preferences.density {
            Density::Comfortable => "comfortable",
            Density::Compact => "compact",
        }
        .into(),
    );
    settings.set_message_size(
        match preferences.message_size {
            MessageSize::Small => "small",
            MessageSize::Default => "default",
            MessageSize::Large => "large",
        }
        .into(),
    );
    settings.set_language(
        match preferences.language {
            Language::System => "system",
            Language::English => "english",
            Language::Russian => "russian",
        }
        .into(),
    );

    // Slint's empty language picks the bundle default, not the OS language.
    let locale = (preferences.language == Language::System)
        .then(sys_locale::get_locale)
        .flatten();
    let code = language_code(preferences.language, locale.as_deref());
    let unavailable = slint::select_bundled_translation(code).is_err() && code == "ru";
    if unavailable {
        let _ = slint::select_bundled_translation("en");
    }
    settings.set_language_unavailable(unavailable);
}

fn bind_choices(ui: &Postroom, persist: impl Fn(AppearancePreferences) + 'static) {
    let weak = ui.as_weak();
    ui.global::<AppearanceSettings>()
        .on_select(move |group, key| {
            let Some(ui) = weak.upgrade() else { return };
            let settings = ui.global::<AppearanceSettings>();
            if !settings.get_ready() {
                return;
            }
            let previous = read(&ui);
            let Some(updated) = selection(previous, group.as_str(), key.as_str()) else {
                return;
            };
            // Also reevaluate System after a locale change and allow retrying a failed write.
            apply(&ui, updated);
            if updated != previous || settings.get_load_failed() || settings.get_save_failed() {
                persist(updated);
            }
        });
}

pub(super) fn wire(ui: &Postroom, runtime: &Handle) -> JoinHandle<()> {
    let (system_contrast, system_motion) = system_accessibility();
    let settings = ui.global::<AppearanceSettings>();
    settings.set_system_high_contrast(system_contrast);
    settings.set_system_reduce_motion(system_motion);
    // Only the latest complete snapshot is queued. One writer commits it
    // before starting another write, even when choices change quickly.
    let (sender, mut receiver) = watch::channel(None::<AppearancePreferences>);
    bind_choices(ui, move |preferences| {
        let _ = sender.send(Some(preferences));
    });
    let weak = ui.as_weak();
    runtime.spawn(async move {
        let (store, loaded) = tokio::task::spawn_blocking(|| {
            let store = AppearanceStore::profile();
            let loaded = store.as_ref().and_then(|store| store.load().ok());
            (store, loaded)
        })
        .await
        .unwrap_or((None, None));
        let _ = weak.upgrade_in_event_loop(move |ui| {
            apply(&ui, loaded.unwrap_or_default());
            let settings = ui.global::<AppearanceSettings>();
            settings.set_load_failed(loaded.is_none());
            settings.set_ready(true);
        });

        while receiver.changed().await.is_ok() {
            let Some(preferences) = *receiver.borrow_and_update() else {
                continue;
            };
            let store = store.clone();
            let saved = tokio::task::spawn_blocking(move || {
                store.is_some_and(|store| store.save(preferences).is_ok())
            })
            .await
            .unwrap_or(false);
            let _ = weak.upgrade_in_event_loop(move |ui| {
                let settings = ui.global::<AppearanceSettings>();
                settings.set_save_failed(!saved);
                if saved {
                    settings.set_load_failed(false);
                }
            });
        }
    })
}

pub(super) fn close_writer(ui: &Postroom) {
    // Drop the sender so shutdown can wait for the last chosen snapshot.
    ui.global::<AppearanceSettings>().on_select(|_, _| {});
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Paper;
    use slint::{
        PhysicalSize,
        platform::{Key, WindowEvent},
    };
    use std::{cell::Cell, rc::Rc, time::Duration};

    #[test]
    fn system_language_is_resolved_separately_from_explicit_selection() {
        assert_eq!(language_code(Language::System, Some("ru_RU.UTF-8")), "ru");
        assert_eq!(language_code(Language::English, Some("ru-RU")), "en");
        assert_eq!(language_code(Language::Russian, Some("en-US")), "ru");
        assert_eq!(language_code(Language::System, Some("de-DE")), "en");
        assert_eq!(language_code(Language::System, None), "en");
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for accessibility labels and focus"]
    fn accessibility_choices_are_independent_and_keyboard_reachable() {
        use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};

        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.show().unwrap();
        ui.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        let settings = ui.global::<AppearanceSettings>();
        let paper = ui.global::<Paper>();
        let written = Rc::new(Cell::new(AppearancePreferences::default()));
        let observed = written.clone();
        bind_choices(&ui, move |value| observed.set(value));
        settings.set_ready(true);
        settings.set_system_reduce_motion(true);
        let tick = || mock_elapsed_time(Duration::from_millis(32));
        let press = |key: Key| {
            ui.window()
                .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
            ui.window()
                .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
            tick();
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
        let tab_to = |label: &str| {
            for _ in 0..24 {
                if focused() == label {
                    return;
                }
                press(Key::Tab);
            }
            panic!("could not Tab to {label}, focus ended on {:?}", focused());
        };

        settings.invoke_select("language".into(), "english".into());
        for (width, height, theme) in [(640, 500, "dark"), (1180, 790, "light")] {
            ui.window().set_size(PhysicalSize::new(width, height));
            settings.invoke_select("theme".into(), theme.into());
            ui.invoke_open_appearance();
            tick();
            assert!(ui.get_appearance_open());
            assert_eq!(paper.get_dark(), theme == "dark");
            assert!(!paper.get_high_contrast());
            assert!(paper.get_reduce_motion());

            for label in [
                "Increase contrast",
                "Reduce motion",
                "Use system accessibility settings",
            ] {
                let button = ElementHandle::find_by_accessible_label(&ui, label)
                    .find(|item| item.accessible_role() == Some(AccessibleRole::Button))
                    .unwrap_or_else(|| panic!("missing {label} at {width}"));
                let p = button.absolute_position();
                let size = button.size();
                assert!(p.x >= 0. && p.x + size.width <= width as f32);
                assert!(p.y >= 0. && p.y + size.height <= height as f32);
            }

            tab_to("Increase contrast");
            press(Key::Return);
            assert_eq!(focused(), "Increase contrast");
            assert!(paper.get_high_contrast());
            assert!(paper.get_reduce_motion());
            assert_eq!(written.get().high_contrast, Some(true));
            assert_eq!(written.get().reduce_motion, None);

            tab_to("Reduce motion");
            press(Key::Return);
            assert_eq!(focused(), "Reduce motion");
            assert!(paper.get_high_contrast());
            assert!(!paper.get_reduce_motion());
            assert_eq!(written.get().reduce_motion, Some(false));
            assert_eq!(written.get().high_contrast, Some(true));

            tab_to("Use system accessibility settings");
            press(Key::Return);
            assert!(!paper.get_high_contrast());
            assert!(paper.get_reduce_motion());
            assert_eq!(written.get().high_contrast, None);
            assert_eq!(written.get().reduce_motion, None);
            press(Key::Escape);
            assert!(!ui.get_appearance_open());
        }
        ui.hide().unwrap();
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for shortcut labels and focus"]
    fn shortcuts_page_follows_the_platform_and_restores_focus_on_escape() {
        use crate::ComposerTools;
        use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
        use slint::platform::PointerEventButton;

        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.show().unwrap();
        ui.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        ui.set_signed_in(true);
        ui.set_selected_team("team".into());
        ui.set_selected_room("room".into());
        ui.set_draft("fixture draft".into());
        let composer = ui.global::<ComposerTools>();
        let tick = || mock_elapsed_time(Duration::from_millis(32));
        // Settle the sign-in transition, which intentionally closes existing overlays.
        ui.global::<AppearanceSettings>().set_ready(true);
        tick();
        let find = |label| ElementHandle::find_by_accessible_label(&ui, label).next();
        let button = |label| {
            ElementHandle::find_by_accessible_label(&ui, label)
                .find(|item| item.accessible_role() == Some(AccessibleRole::Button))
                .unwrap_or_else(|| panic!("missing button {label}"))
        };
        let focused_item = || {
            i_slint_core::window::WindowInner::from_pub(ui.window())
                .focus_item
                .borrow()
                .upgrade()
                .expect("a visible control should hold focus")
        };
        let focus_label = || {
            focused_item()
                .accessible_string_property(
                    i_slint_core::accessibility::AccessibleStringProperty::Label,
                )
                .unwrap_or_default()
        };
        let press = |key: Key| {
            let text: slint::SharedString = key.into();
            ui.window()
                .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            tick();
            ui.window()
                .dispatch_event(WindowEvent::KeyReleased { text });
            tick();
        };

        for (width, height, apple) in [(640, 500, false), (1180, 790, true)] {
            slint::select_bundled_translation("en").unwrap();
            ui.window().set_size(PhysicalSize::new(width, height));
            ui.set_quick_switch_captures_shortcut(apple);
            composer.set_send_on_return(apple);
            ui.invoke_open_appearance();
            tick();
            assert!(ui.get_appearance_open());
            button("Keyboard shortcuts").mock_single_click(PointerEventButton::Left);
            tick();
            assert_eq!(focus_label(), "Back to Appearance");

            let switch_label = if apple {
                "⌘K: Switch conversation"
            } else {
                "Ctrl+K: Switch conversation"
            };
            let switch_row = find(switch_label).expect("first shortcut");
            let position = switch_row.absolute_position().y;
            let return_label = if apple {
                "Return: Send the message"
            } else {
                "Enter: Insert a new line"
            };
            let mut saw_return = find(return_label).is_some();
            press(Key::PageDown);
            // A completely clipped row drops out of the accessibility walk.
            // Keep its original handle for checking the change in geometry.
            assert!(switch_row.absolute_position().y < position);
            assert_eq!(find("Ctrl+K: Format a link").is_some(), !apple);
            saw_return |= find(return_label).is_some();
            assert!(saw_return, "missing {return_label} at {width}");
            press(Key::PageUp);
            assert_eq!(find(switch_label).unwrap().absolute_position().y, position);

            let focused = focused_item();
            slint::select_bundled_translation("ru").unwrap();
            tick();
            assert!(
                focused_item() == focused,
                "translation replaced the focused item"
            );
            slint::select_bundled_translation("en").unwrap();
            tick();

            ui.window().dispatch_event(WindowEvent::KeyPressed {
                text: Key::Escape.into(),
            });
            tick();
            assert_eq!(focus_label(), "Keyboard shortcuts");
            ui.window().dispatch_event(WindowEvent::KeyPressRepeated {
                text: Key::Escape.into(),
            });
            tick();
            assert!(ui.get_appearance_open(), "a held Escape closed both pages");
            ui.window().dispatch_event(WindowEvent::KeyReleased {
                text: Key::Escape.into(),
            });
            press(Key::Return);
            assert_eq!(focus_label(), "Back to Appearance");
            press(Key::Return);
            assert_eq!(focus_label(), "Keyboard shortcuts");
            press(Key::Escape);
            assert!(!ui.get_appearance_open());
            assert_eq!(focus_label(), "Workspace menu");
            assert_eq!(ui.get_draft(), "fixture draft");
        }
        ui.hide().unwrap();
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for localized buttons and focus"]
    fn appearance_buttons_switch_language_and_restore_focus_at_both_entry_points() {
        use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
        use slint::platform::PointerEventButton;
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.show().unwrap();
        ui.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        let settings = ui.global::<AppearanceSettings>();
        settings.set_ready(true);
        bind_choices(&ui, |_| {});
        let tick = || {
            mock_elapsed_time(Duration::from_millis(32));
            mock_elapsed_time(Duration::from_millis(32));
        };
        let button = |label| {
            ElementHandle::find_by_accessible_label(&ui, label)
                .find(|item| item.accessible_role() == Some(AccessibleRole::Button))
                .unwrap_or_else(|| panic!("Missing button {label}"))
        };
        let click = |label| {
            button(label).mock_single_click(PointerEventButton::Left);
            tick();
        };
        let press = |key: Key| {
            ui.window()
                .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
            ui.window()
                .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
            tick();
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
        for (width, height) in [(640, 500), (1180, 790)] {
            ui.window().set_size(PhysicalSize::new(width, height));
            ui.set_signed_in(false);
            settings.invoke_select("language".into(), "english".into());
            ui.set_error_text("Mattermost could not verify that code. Try a current code.".into());
            tick();
            click("Appearance…");
            assert!(ui.get_appearance_open());
            assert_eq!(focused(), "Close Appearance");
            click("Theme: Dark");
            assert_eq!(focused(), "Theme: Dark");
            click("Language: Русский");
            assert_eq!(focused(), "Язык: Русский");
            assert_eq!(settings.get_language(), "russian");
            assert_eq!(button("Язык: Русский").accessible_checked(), Some(true));
            press(Key::Escape);
            assert!(
                !ui.get_appearance_open(),
                "Escape did not dismiss at {width}"
            );
            let opener = focused();
            press(Key::Return);
            assert!(
                ui.get_appearance_open(),
                "Escape left focus on {opener:?} at {width} and Return did not reopen"
            );
            press(Key::Escape);
            assert_eq!(opener, "Оформление…");
            assert!(
                ElementHandle::find_by_accessible_label(
                    &ui,
                    "Код не подошёл. Введите текущий код из приложения."
                )
                .next()
                .is_some()
            );

            ui.set_error_text("".into());
            ui.set_signed_in(true);
            ui.set_supports_notifications(true);
            ui.set_selected_team("team".into());
            ui.set_selected_room("room".into());
            // Workspace content can coincide with the English text of a status.
            ui.set_channel_name("Connected".into());
            ui.set_status_text("Connected".into());
            ui.set_draft("Не отправлять".into());
            tick();
            if width > 640 {
                assert!(
                    ElementHandle::find_by_accessible_label(&ui, "Подключено")
                        .next()
                        .is_some()
                );
            }
            click("Меню рабочего пространства");
            click("Оформление…");
            assert!(ui.get_appearance_open());
            click("Тема: Тёмная");
            assert!(ui.global::<Paper>().get_dark());
            click("Язык: English");
            assert_eq!(settings.get_language(), "english");
            assert_eq!(button("Language: English").accessible_checked(), Some(true));
            press(Key::Escape);
            assert!(!ui.get_appearance_open());
            assert_eq!(focused(), "Workspace menu");
            assert_eq!(ui.get_draft(), "Не отправлять");
            assert_eq!(ui.get_channel_name(), "Connected");
            assert_eq!(ui.get_selected_room(), "room");
        }
        ui.hide().unwrap();
    }

    #[test]
    fn appearance_choices_apply_and_escape_preserves_the_session_at_both_widths() {
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.show().unwrap();
        let settings = ui.global::<AppearanceSettings>();
        let paper = ui.global::<Paper>();
        let written = Rc::new(Cell::new(AppearancePreferences::default()));
        let observed = written.clone();
        bind_choices(&ui, move |value| observed.set(value));
        settings.set_ready(true);
        ui.set_server_address("https://fixture.example.org".into());

        for (width, height) in [(640, 500), (1180, 790)] {
            ui.window().set_size(PhysicalSize::new(width, height));
            ui.set_signed_in(width > 640);
            ui.set_selected_room("fixture-room".into());
            ui.set_thread_root("fixture-thread".into());
            ui.set_draft("channel draft".into());
            ui.set_reply_draft("thread draft".into());
            // Changing sessions dismisses open panels. Let that transition finish
            // before initiating the next user action.
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(32));
            ui.invoke_open_appearance();
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(50));
            assert!(
                ui.get_appearance_open(),
                "appearance did not open at {width}"
            );

            settings.invoke_select("theme".into(), "dark".into());
            settings.invoke_select("density".into(), "compact".into());
            settings.invoke_select("message-size".into(), "large".into());
            settings.invoke_select("language".into(), "russian".into());
            assert!(paper.get_dark());
            assert!(paper.get_compact_timeline());
            assert_eq!(paper.get_message_font_size(), 18.0);
            assert_eq!(written.get().language, Language::Russian);
            assert!(!settings.get_language_unavailable());

            settings.invoke_select("theme".into(), "light".into());
            assert!(!paper.get_dark());
            settings.invoke_select("theme".into(), "system".into());
            settings.invoke_select("density".into(), "comfortable".into());
            settings.invoke_select("message-size".into(), "default".into());
            settings.invoke_select("language".into(), "system".into());
            assert_eq!(written.get(), AppearancePreferences::default());
            assert_eq!(paper.get_message_font_size(), 15.0);

            ui.window().dispatch_event(WindowEvent::KeyPressed {
                text: Key::Escape.into(),
            });
            ui.window().dispatch_event(WindowEvent::KeyReleased {
                text: Key::Escape.into(),
            });
            assert!(!ui.get_appearance_open());
            assert_eq!(ui.get_server_address(), "https://fixture.example.org");
            assert_eq!(ui.get_selected_room(), "fixture-room");
            assert_eq!(ui.get_thread_root(), "fixture-thread");
            assert_eq!(ui.get_draft(), "channel draft");
            assert_eq!(ui.get_reply_draft(), "thread draft");
        }
        ui.hide().unwrap();
    }
}

#[cfg(test)]
mod layout_test;
