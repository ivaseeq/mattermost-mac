use super::*;
use serde_json::json;

fn category(kind: &str, id: &str, channel_ids: &[&str], collapsed: bool) -> SidebarCategory {
    serde_json::from_value(json!({
        "id":id, "type":kind, "user_id":"viewer", "team_id":"team",
        "display_name":id, "channel_ids":channel_ids, "collapsed":collapsed,
        "sorting":"manual", "muted":false
    }))
    .unwrap()
}

fn room(id: &str, direct: bool) -> RoomLine {
    RoomLine {
        id: id.into(),
        name: id.into(),
        detail: String::new(),
        unread: 5,
        mentions: 2,
        last_post_at: 0,
        direct,
    }
}

#[test]
fn server_order_keeps_shared_rooms_reachable_and_totals_collapsed_categories() {
    let rows = vec![
        category("favorites", "fav", &["shared"], true),
        category("custom", "Projects", &["shared", "hidden"], false),
        category("custom", "Read later", &["later", "denied"], true),
        category("channels", "channels", &[], false),
        category("direct_messages", "dm", &[], false),
    ];
    let rooms = vec![
        room("shared", false),
        room("hidden", false),
        room("later", false),
        room("new", false),
        room("denied", false),
        room("dm", true),
    ];
    let denied = HashMap::from([("denied".into(), "team".into())]);
    let lines = grouped(&rows, &rooms, &[], &denied);
    let group_ids: Vec<_> = lines
        .iter()
        .filter_map(|line| match line {
            Line::Heading { category, .. } => Some(category.id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        group_ids,
        ["fav", "Projects", "Read later", "channels", "dm"]
    );
    assert!(matches!(
        &lines[0],
        Line::Heading {
            unread: 5,
            mentions: 2,
            ..
        }
    ));
    assert!(matches!(&lines[1], Line::Room { room, favorite: true } if room.id == "shared"));
    assert!(lines.iter().any(
        |line| matches!(line, Line::Heading { category, unread: 5, mentions: 2 }
        if category.id == "Read later")
    ));
    let ids: Vec<_> = lines
        .iter()
        .filter_map(|line| match line {
            Line::Room { room, .. } => Some(room.id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(ids, ["shared", "hidden", "new", "dm"]);
}

#[test]
fn overlapping_favorite_counts_only_where_the_channel_is_listed() {
    let rows = vec![
        category("custom", "Projects", &["shared"], false),
        category("favorites", "fav", &["shared"], false),
        category("channels", "channels", &[], false),
        category("direct_messages", "dm", &[], false),
    ];
    let rooms = vec![room("shared", false)];
    let lines = grouped(&rows, &rooms, &[], &HashMap::new());
    assert!(
        matches!(&lines[0], Line::Heading { category, unread: 0, mentions: 0 } if category.id == "Projects")
    );
    assert!(
        matches!(&lines[1], Line::Heading { category, unread: 5, mentions: 2 } if category.id == "fav")
    );
    assert!(matches!(&lines[2], Line::Room { room, favorite: true } if room.id == "shared"));
    assert_eq!(lines.len(), rows.len() + 1);
}

#[test]
fn standard_only_categories_leave_the_original_list_in_place() {
    let rows = vec![
        category("favorites", "fav", &[], false),
        category("channels", "channels", &[], false),
        category("direct_messages", "dm", &[], false),
    ];
    assert!(grouped(&rows, &[room("public", false)], &[], &HashMap::new()).is_empty());
}

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for live workspace focus"]
fn categories_workspace_route_takes_and_restores_keyboard_focus_at_minimum_size() {
    use i_slint_backend_testing::{ElementHandle, mock_elapsed_time};
    use slint::{
        ComponentHandle,
        platform::{Key, PointerEventButton, WindowEvent},
    };
    use std::{sync::Arc, time::Duration};

    assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
    i_slint_backend_testing::init_no_event_loop();
    let ui = Postroom::new().unwrap();
    let state = Ui::default();
    let (commands, mut received) = tokio::sync::mpsc::unbounded_channel();
    wire(&ui, &state, &commands);
    ui.on_filter_rooms(crate::filter_rooms);
    let mut view = Snapshot::default();
    view.signed_in = true;
    view.epoch = 8;
    view.selection.team = "team".into();
    view.sidebar_categories.team = "team".into();
    view.sidebar_categories.available = true;
    view.sidebar_categories.revision = 1;
    view.sidebar_categories.rows = Arc::new(vec![
        category("favorites", "fav", &[], false),
        category("custom", "Projects", &[], false),
        category("channels", "channels", &[], false),
        category("direct_messages", "dm", &[], false),
    ]);
    let update = |view: &Snapshot, prior: &Snapshot| {
        state.lock().unwrap().view = Arc::new(view.clone());
        render(&ui, view, prior, false);
        mock_elapsed_time(Duration::from_millis(32));
    };
    ui.set_signed_in(true);
    ui.set_selected_team("team".into());
    ui.window().set_size(slint::PhysicalSize::new(640, 500));
    ui.show().unwrap();
    ui.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    update(&view, &Snapshot::default());
    let button = |name| {
        ElementHandle::find_by_accessible_label(&ui, name)
            .find(|item| {
                item.accessible_role() == Some(i_slint_backend_testing::AccessibleRole::Button)
            })
            .unwrap_or_else(|| panic!("missing {name}"))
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
    let press = |key: slint::SharedString| {
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: key.clone() });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: key });
        mock_elapsed_time(Duration::from_millis(32));
    };
    button("Workspace menu").mock_single_click(PointerEventButton::Left);
    mock_elapsed_time(Duration::from_millis(32));
    for _ in 0..10 {
        if focus() == "Channel categories" {
            break;
        }
        press(Key::DownArrow.into());
    }
    assert_eq!(focus(), "Channel categories");
    press(Key::Return.into());
    assert!(
        matches!(received.try_recv(), Ok(Command::SidebarCategories(8, team, Action::Open)) if team == "team")
    );

    let prior = view.clone();
    view.sidebar_categories.open = true;
    update(&view, &prior);
    assert_eq!(focus(), "Close channel categories");
    let create = button("Create category");
    assert!(create.absolute_position().y + create.size().height <= 500.0);
    create.mock_single_click(PointerEventButton::Left);
    mock_elapsed_time(Duration::from_millis(32));
    assert_eq!(focus(), "Category name");
    assert!(received.try_recv().is_err());
    press(Key::Escape.into());
    assert_eq!(focus(), "Close channel categories");
    press(Key::Escape.into());
    assert!(
        matches!(received.try_recv(), Ok(Command::SidebarCategories(8, team, Action::Close)) if team == "team")
    );

    let prior = view.clone();
    view.sidebar_categories.open = false;
    update(&view, &prior);
    assert_eq!(focus(), "Workspace menu");

    let prior = view.clone();
    view.rooms = vec![room("Hidden conversation", false)];
    Arc::make_mut(&mut view.sidebar_categories.rows)[1] =
        category("custom", "Projects", &["Hidden conversation"], true);
    ui.set_rooms(ModelRc::new(VecModel::from(crate::sidebar_rows(&view))));
    update(&view, &prior);
    button("Channels").mock_single_click(PointerEventButton::Left);
    mock_elapsed_time(Duration::from_millis(32));
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Hidden conversation")
            .next()
            .is_none()
    );
    ui.set_room_query("hidden".into());
    mock_elapsed_time(Duration::from_millis(32));
    assert_eq!(
        ElementHandle::find_by_accessible_label(&ui, "Hidden conversation")
            .filter(|item| item.accessible_role()
                == Some(i_slint_backend_testing::AccessibleRole::ListItem))
            .count(),
        1
    );
    ui.set_room_query("".into());
    mock_elapsed_time(Duration::from_millis(32));
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Hidden conversation")
            .next()
            .is_none()
    );
    ui.hide().unwrap();
}
