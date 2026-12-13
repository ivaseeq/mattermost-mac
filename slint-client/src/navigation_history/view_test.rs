use super::*;
use crate::{RoomRow, Visibility, controller::RoomLine};
use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
use slint::{
    ModelRc, PhysicalSize, SharedString, VecModel,
    platform::{Key, PointerEventButton, WindowEvent},
};
use std::{sync::Arc, time::Duration};

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for the rendered history buttons"]
fn history_wiring_restores_editor_and_ignores_cancelled_navigation() {
    assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
    i_slint_backend_testing::init_no_event_loop();
    let ui = Postroom::new().unwrap();
    ui.window().set_size(PhysicalSize::new(1180, 700));
    ui.set_quick_switch_captures_shortcut(true);
    ui.set_rooms(ModelRc::new(VecModel::<RoomRow>::default()));
    let state = Ui::default();
    let navigation = Navigation::default();
    let visibility = Visibility::default();
    let (commands, mut received) = tokio::sync::mpsc::unbounded_channel();
    wire(&ui, &state, &commands, &navigation);
    ui.show().unwrap();
    ui.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    let history = ui.global::<NavigationHistory>();
    let tick = || mock_elapsed_time(Duration::from_millis(50));
    let show = |view| {
        crate::render(&ui, &state, &navigation, &visibility, Arc::new(view));
        tick();
    };
    let snapshot = |room: &str, intent, history_finished| {
        let mut view = Snapshot {
            epoch: 1,
            intent,
            history_finished,
            signed_in: true,
            account: "reader".into(),
            rooms: ["a", "b", "c"]
                .map(|id| RoomLine {
                    id: id.into(),
                    name: id.into(),
                    detail: String::new(),
                    unread: 0,
                    mentions: 0,
                    last_post_at: 0,
                    direct: false,
                })
                .into(),
            teams: vec![("team".into(), "Team".into())],
            history_address: Some(Address {
                team: "team".into(),
                room: room.into(),
                thread: None,
                context: None,
            }),
            ..Default::default()
        };
        view.selection.team = "team".into();
        view.selection.room = Some(room.into());
        view.draft.text = format!("{room} draft");
        view
    };
    let click = |label, role| {
        ElementHandle::find_by_accessible_label(&ui, label)
            .find(|item| item.accessible_role() == Some(role))
            .unwrap()
            .mock_single_click(PointerEventButton::Left);
        tick();
    };
    let key = |text: SharedString, pressed| {
        ui.window().dispatch_event(if pressed {
            WindowEvent::KeyPressed { text }
        } else {
            WindowEvent::KeyReleased { text }
        });
    };
    let shortcut = |arrow: &str| {
        key(Key::Control.into(), true);
        key(arrow.into(), true);
        key(arrow.into(), false);
        key(Key::Control.into(), false);
        tick();
    };

    show(snapshot("a", 0, false));
    history.invoke_remember_editor("team/a".into(), 0, 1);
    navigation.store(1, Ordering::Release);
    show(snapshot("b", 1, false));
    assert!(history.get_can_back() && !history.get_can_forward());
    click("Go back in history (Command+[)", AccessibleRole::Button);
    assert!(matches!(
        received.try_recv(),
        Ok(Command::VisitHistory(1, 2, address, _)) if address.room == "a"
    ));
    assert_eq!(ui.get_selected_room(), "b");

    navigation.store(3, Ordering::Release);
    show(snapshot("a", 2, true)); // Arrived after a newer route started.
    assert_eq!(ui.get_selected_room(), "b");
    show(snapshot("c", 3, false));
    shortcut("[");
    assert!(matches!(
        received.try_recv(),
        Ok(Command::VisitHistory(1, 4, address, _)) if address.room == "b"
    ));
    show(snapshot("b", 4, true));
    assert!(history.get_can_forward());
    shortcut("[");
    assert!(matches!(
        received.try_recv(),
        Ok(Command::VisitHistory(1, 5, address, _)) if address.room == "a"
    ));
    show(snapshot("a", 5, true));
    assert_eq!(ui.get_draft(), "a draft");
    let selection = history.get_restore();
    assert_eq!((selection.anchor, selection.cursor), (0, 1));
    let focused = WindowInner::from_pub(ui.window())
        .focus_item
        .borrow()
        .upgrade()
        .unwrap();
    assert!(focused.downcast::<TextInput>().is_some());
    ui.window().dispatch_event(WindowEvent::internal(
        i_slint_core::input::InternalKeyEvent {
            event_type: i_slint_core::input::KeyEventType::UpdateComposition,
            preedit_text: "にほ".into(),
            ..Default::default()
        },
    ));
    tick();
    shortcut("]");
    assert!(received.try_recv().is_err());
    assert_eq!(ui.get_selected_room(), "a");
    click("Go forward in history (Command+])", AccessibleRole::Button);
    assert!(matches!(
        received.try_recv(),
        Ok(Command::VisitHistory(1, 6, address, _)) if address.room == "b"
    ));
    show(snapshot("b", 6, true));
    assert_eq!(ui.get_draft(), "b draft");
    ui.window().set_size(PhysicalSize::new(640, 500));
    tick();
    click("Workspace menu", AccessibleRole::Button);
    click("Go forward in history (Command+])", AccessibleRole::Button);
    assert!(matches!(
        received.try_recv(),
        Ok(Command::VisitHistory(1, 7, address, _)) if address.room == "c"
    ));
    ui.hide().unwrap();
}
