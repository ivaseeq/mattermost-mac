use crate::{Postroom, RoomRow, controller::Snapshot};
use i_slint_core::{items::TextInput, window::WindowInner};
use slint::{ComponentHandle, FilterModel, Model, ModelRc, SharedString};

fn filter(rooms: ModelRc<RoomRow>, query: SharedString) -> ModelRc<RoomRow> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return rooms;
    }
    ModelRc::new(FilterModel::new(rooms, move |room: &RoomRow| {
        room.name.to_lowercase().contains(&query)
    }))
}

pub(super) fn is_current(view: &Snapshot, intent: u64, id: &str) -> bool {
    view.signed_in
        && !view.selection.team.is_empty()
        && view.intent == intent
        && (id.is_empty() || view.rooms.iter().any(|room| room.id == id))
}

pub(super) fn wire(ui: &Postroom) {
    ui.set_quick_switch_captures_shortcut(cfg!(target_os = "macos"));
    ui.on_filter_quick_rooms(filter);
    ui.on_find_quick_room(|rooms, id| {
        rooms
            .iter()
            .position(|room| room.id == id)
            .and_then(|row| i32::try_from(row).ok())
            .unwrap_or(-1)
    });
    let weak = ui.as_weak();
    ui.on_quick_switch_shortcut_allowed(move || {
        // Slint has no declarative preedit property for another component's focused item.
        weak.upgrade().is_some_and(|ui| {
            let item = WindowInner::from_pub(ui.window())
                .focus_item
                .borrow()
                .upgrade();
            item.and_then(|item| item.downcast::<TextInput>())
                .is_none_or(|input| {
                    TextInput::FIELD_OFFSETS
                        .preedit_text()
                        .apply_pin(input.as_pin_ref())
                        .get()
                        .is_empty()
                })
        })
    });
}

#[cfg(test)]
mod tests {
    use crate::{Postroom, RoomRow};
    use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
    use slint::{
        ComponentHandle, ModelRc, VecModel,
        platform::{Key, PointerEventButton, WindowEvent},
    };
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
        time::Duration,
    };

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered conversation controls"]
    fn quick_switch_keys_keep_drafts_and_activate_the_exact_current_result() {
        assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        super::wire(&ui);
        ui.window().set_size(slint::PhysicalSize::new(1180, 790));
        ui.show().unwrap();
        ui.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        ui.set_signed_in(true);
        ui.set_selected_team("team".into());
        ui.set_selected_room("original".into());
        ui.set_thread_root("thread".into());
        ui.set_draft("channel draft".into());
        ui.set_reply_draft("thread draft".into());
        ui.set_room_query("sidebar text".into());
        ui.set_unread_only(true);

        let row = |id: &str, name: &str, direct| RoomRow {
            id: id.into(),
            name: name.into(),
            direct,
            ..Default::default()
        };
        let rooms = Rc::new(VecModel::from(vec![
            row("first", "Проект", false),
            row("group", "Проект", true),
            row("another", "Проект Beta", false),
        ]));
        ui.set_rooms(ModelRc::from(rooms.clone()));
        let chosen = Rc::new(RefCell::new(Vec::new()));
        let observed = chosen.clone();
        ui.on_quick_switch_current(|_| true);
        ui.on_select_room(move |id| observed.borrow_mut().push(id.to_string()));
        let search_opens = Rc::new(Cell::new(0));
        let observed = search_opens.clone();
        ui.global::<crate::PostActions>()
            .on_show_search(move || observed.set(observed.get() + 1));

        let settle = || mock_elapsed_time(Duration::from_millis(32));
        let press = |text: slint::SharedString| {
            ui.window()
                .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            ui.window()
                .dispatch_event(WindowEvent::KeyReleased { text });
            settle();
        };
        let shortcut_letter = |letter: &str| {
            ui.window().dispatch_event(WindowEvent::KeyPressed {
                text: Key::Control.into(),
            });
            press(letter.into());
            ui.window().dispatch_event(WindowEvent::KeyReleased {
                text: Key::Control.into(),
            });
            settle();
        };
        let shortcut = || shortcut_letter("k");
        let search = || ElementHandle::find_by_accessible_label(&ui, "Find a conversation").next();
        settle();
        ElementHandle::find_by_accessible_label(&ui, "Search messages")
            .find(|item| item.accessible_role() == Some(AccessibleRole::Button))
            .unwrap()
            .mock_single_click(PointerEventButton::Left);
        assert_eq!(search_opens.get(), 1);
        shortcut();
        assert!(search().is_some());
        press(Key::Escape.into());
        assert!(search().is_none());
        assert!(chosen.borrow().is_empty());
        assert_eq!(ui.get_selected_room(), "original");
        assert_eq!(ui.get_thread_root(), "thread");
        assert_eq!(ui.get_draft(), "channel draft");
        assert_eq!(ui.get_reply_draft(), "thread draft");
        assert_eq!(ui.get_room_query(), "sidebar text");
        assert!(ui.get_unread_only());

        // Return reaches the original Search button after the popup closes.
        press(Key::Return.into());
        assert_eq!(search_opens.get(), 2);
        shortcut();
        press("ПРО".into());
        press(Key::DownArrow.into());
        rooms.remove(1);
        settle();
        press(Key::Return.into());
        assert!(
            chosen.borrow().is_empty(),
            "the removed result cannot activate a neighbor"
        );

        press(Key::Escape.into());
        rooms.insert(1, row("group", "Проект", true));
        shortcut();
        press("ПРО".into());
        press(Key::DownArrow.into());
        // A live resort moves the highlighted ID down one position. The
        // highlight stays on the same conversation and Return must follow it.
        rooms.insert(0, row("new", "Проект Avalon", false));
        settle();
        press(Key::Return.into());
        assert_eq!(chosen.borrow().as_slice(), ["group"]);
        assert!(search().is_none());

        let button = |label| {
            ElementHandle::find_by_accessible_label(&ui, label)
                .find(|item| item.accessible_role() == Some(AccessibleRole::Button))
                .unwrap()
        };
        button("Workspace menu").mock_single_click(PointerEventButton::Left);
        settle();
        button("Switch conversation").mock_single_click(PointerEventButton::Left);
        settle();
        assert!(
            search().is_some(),
            "the workspace menu did not open the switcher"
        );
        ElementHandle::find_by_accessible_label(&ui, "Проект Beta")
            .find(|item| item.accessible_role() == Some(AccessibleRole::ListItem))
            .unwrap()
            .mock_single_click(PointerEventButton::Left);
        assert_eq!(chosen.borrow().as_slice(), ["group", "another"]);

        let links = Rc::new(Cell::new(0));
        let observed = links.clone();
        ui.global::<crate::ComposerTools>()
            .on_format(move |_, _, _, action| {
                assert_eq!(action, "link");
                observed.set(observed.get() + 1);
                Default::default()
            });
        ElementHandle::find_by_accessible_label(&ui, "Reply message")
            .find(|item| item.accessible_role() == Some(AccessibleRole::TextInput))
            .unwrap()
            .mock_single_click(PointerEventButton::Left);
        ui.set_quick_switch_captures_shortcut(false);
        shortcut();
        assert!(search().is_none());
        assert_eq!(links.get(), 1);

        ui.set_quick_switch_captures_shortcut(true);
        shortcut();
        assert!(search().is_some());
        assert_eq!(links.get(), 1);
        press(Key::Escape.into());

        // On the Russian layout the same physical key is reported as Л.
        // Keep Command-K global on Apple and Ctrl-K local to other editors.
        let text = ui.get_reply_draft();
        shortcut_letter("л");
        assert!(
            search().is_some(),
            "Command-K was lost in the Russian layout"
        );
        assert_eq!(ui.get_reply_draft(), text);
        press(Key::Escape.into());
        ui.set_quick_switch_captures_shortcut(false);
        shortcut_letter("Л");
        assert!(search().is_none());
        assert_eq!(links.get(), 2);
        press("л".into());
        assert!(search().is_none());
        assert!(ui.get_reply_draft().contains('л'));
    }
}
