use crate::controller::{
    Command, Snapshot,
    channel_directory::{Action, InfoEdit, Page},
};
use crate::{ChannelDirectory, DirectoryRow, Postroom, Sender, Ui};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

pub(crate) fn wire(ui: &Postroom, state: &Ui, commands: &Sender) {
    let send = {
        let (state, commands) = (state.clone(), commands.clone());
        move |action| {
            let view = &state.lock().unwrap().view;
            let _ = commands.send(Command::Channel(view.epoch, view.intent, action));
        }
    };
    let panel = ui.global::<ChannelDirectory>();
    panel.on_show({
        let send = send.clone();
        move |page| {
            let page = match page.as_str() {
                "browse" => Page::Browse,
                "create" => Page::Create,
                "people" => Page::People,
                "members" => Page::Members,
                "info" => Page::Info,
                "add" => Page::Add,
                _ => Page::Closed,
            };
            send(Action::Show(page));
        }
    });
    panel.on_search({
        let send = send.clone();
        move |query| send(Action::Search(query.into()))
    });
    panel.on_create({
        let send = send.clone();
        move |name, url, private| send(Action::Create(name.into(), url.into(), private))
    });
    panel.on_save_info({
        let commands = commands.clone();
        move |id, stamp, header, purpose| {
            let mut parts = stamp.as_str().split(':');
            let (Some(epoch), Some(intent), Some(revision), None) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                return;
            };
            let (Ok(epoch), Ok(intent), Ok(revision)) =
                (epoch.parse(), intent.parse(), revision.parse())
            else {
                return;
            };
            let _ = commands.send(Command::Channel(
                epoch,
                intent,
                Action::SaveInfo(
                    id.into(),
                    revision,
                    mm_client::ChannelText {
                        header: header.into(),
                        purpose: purpose.into(),
                    },
                ),
            ));
        }
    });
    panel.on_action(move |action, id| {
        let action = match action.as_str() {
            "open" => Action::Open(id.into()),
            "peer" => Action::TogglePeer(id.into()),
            "add" => Action::Add(id.into()),
            "remove" => Action::Remove(id.into()),
            "make-admin" => Action::Admin(id.into(), true),
            "remove-admin" => Action::Admin(id.into(), false),
            "more" => Action::More,
            "start" => Action::Start,
            "leave" => Action::Leave,
            "edit-info" => Action::EditInfo(id.into()),
            "cancel-info" => Action::CancelEditInfo(id.into()),
            "retry-info-edit" => Action::RetryEditInfo(id.into()),
            "mute" => Action::SetMuted(id.into(), true),
            "unmute" => Action::SetMuted(id.into(), false),
            _ => return,
        };
        send(action);
    });
}

pub(crate) fn render(ui: &Postroom, view: &Snapshot, old: &Snapshot) {
    let panel = &view.channel_panel;
    let target = ui.global::<ChannelDirectory>();
    // The fields live above the conditional Slint editor so a same-route
    // access check can remove the form without destroying the only copy.
    let edit_key = panel
        .info_edit_id
        .filter(|_| view.signed_in && panel.page == Page::Info)
        .map(|id| {
            format!(
                "{}:{}:{}:{id}",
                view.epoch, view.intent, view.selection.revision
            )
        })
        .unwrap_or_default();
    if target.get_info_draft_key().as_str() != edit_key {
        target.set_info_draft_key("".into());
        target.set_info_draft_header("".into());
        target.set_info_draft_purpose("".into());
        if !edit_key.is_empty()
            && let Some(info) = &panel.info
        {
            target.set_info_draft_header(info.header.as_str().into());
            target.set_info_draft_purpose(info.purpose.as_str().into());
            target.set_info_draft_key(edit_key.into());
        }
    }
    let info_available = view.selection.room.as_ref().is_some_and(|id| {
        !view.denied_rooms.contains_key(id)
            && view.rooms.iter().any(|room| &room.id == id && !room.direct)
    });
    if target.get_info_available() != info_available {
        target.set_info_available(info_available);
    }
    // Browse actions depend on the latest joined-room list as well as the query.
    if panel == &old.channel_panel
        && (panel.page != Page::Browse || view.rooms == old.rooms)
        && (panel.page != Page::Info || view.selection.room == old.selection.room)
    {
        return;
    }
    let rows: Vec<_> = match panel.page {
        Page::Browse => panel
            .rooms
            .iter()
            .map(|room| {
                let joined = view.rooms.iter().any(|entry| entry.id == room.id);
                DirectoryRow {
                    id: room.id.as_str().into(),
                    name: room.name.as_str().into(),
                    detail: room.detail.as_str().into(),
                    action: if joined { "Open" } else { "Join" }.into(),
                    ..DirectoryRow::default()
                }
            })
            .collect(),
        Page::Members => panel
            .members
            .iter()
            .map(|member| {
                let mine = member.user.username == view.account;
                let can_remove = !mine && panel.permissions.can_remove(member);
                let can_change_role = !mine && !member.guest && panel.permissions.manage_roles;
                DirectoryRow {
                    id: member.user.id.as_str().into(),
                    name: format!("@{}", member.user.username).into(),
                    detail: if member.admin {
                        "Channel admin"
                    } else if member.guest {
                        "Guest"
                    } else {
                        "Member"
                    }
                    .into(),
                    action: if mine {
                        "You"
                    } else if can_remove || can_change_role {
                        "Manage"
                    } else {
                        ""
                    }
                    .into(),
                    can_remove,
                    can_change_role,
                    admin: member.admin,
                }
            })
            .collect(),
        Page::People | Page::Add => panel
            .people
            .iter()
            .map(|person| {
                let action = if panel.page == Page::Add {
                    "Add"
                } else if panel.peers.iter().any(|peer| peer.id == person.id) {
                    "Selected"
                } else {
                    "Select"
                };
                DirectoryRow {
                    id: person.id.as_str().into(),
                    name: format!("@{}", person.username).into(),
                    action: action.into(),
                    ..DirectoryRow::default()
                }
            })
            .collect(),
        _ => Vec::new(),
    };
    let peers: Vec<_> = panel
        .peers
        .iter()
        .map(|person| DirectoryRow {
            id: person.id.as_str().into(),
            name: format!("@{}", person.username).into(),
            ..DirectoryRow::default()
        })
        .collect();
    update_rows(target.get_rows(), rows, |model| target.set_rows(model));
    update_rows(target.get_peers(), peers, |model| target.set_peers(model));
    target.set_context_name(panel.title.as_str().into());
    target.set_loading(panel.loading);
    target.set_saving(panel.saving);
    target.set_more(panel.more);
    target.set_can_add(panel.permissions.manage_members);
    target.set_can_leave(panel.can_leave);
    target.set_error(panel.error.as_str().into());
    target.set_notice(panel.notice.as_str().into());
    target.set_info(panel.info.as_ref().map_or_else(Default::default, |info| {
        crate::ChannelDetails {
            ready: true,
            name: info.name.as_str().into(),
            header: info.header.as_str().into(),
            purpose: info.purpose.as_str().into(),
            private_channel: info.visibility == mm_client::ChannelVisibility::Private,
            room_id: view.selection.room.as_deref().unwrap_or_default().into(),
            mute_known: info.muted.is_some(),
            muted: info.muted.unwrap_or_default(),
        }
    }));
    target.set_info_edit_room(
        panel
            .info_edit_id
            .and(view.selection.room.as_deref())
            .unwrap_or_default()
            .into(),
    );
    target.set_info_save_stamp(
        panel
            .info_save_revision
            .map(|revision| format!("{}:{}:{revision}", view.epoch, view.intent))
            .unwrap_or_default()
            .into(),
    );
    target.set_info_edit(
        match panel.info_edit {
            InfoEdit::Closed => "",
            InfoEdit::Editing => "editing",
            InfoEdit::Checking => "checking",
            InfoEdit::Conflict => "conflict",
            InfoEdit::Saved => "saved",
            InfoEdit::Unavailable => "unavailable",
        }
        .into(),
    );
    target.set_page(
        match panel.page {
            Page::Closed => "",
            Page::Browse => "browse",
            Page::Create => "create",
            Page::Members => "members",
            Page::Info => "info",
            Page::Add => "add",
            Page::People => "people",
        }
        .into(),
    );
}

fn update_rows(
    model: ModelRc<DirectoryRow>,
    rows: Vec<DirectoryRow>,
    install: impl FnOnce(ModelRc<DirectoryRow>),
) {
    if model.as_any().is::<VecModel<DirectoryRow>>() {
        let before: Vec<_> = model.iter().collect();
        crate::update_rows(model, &before, &rows, Clone::clone);
    } else {
        install(ModelRc::new(VecModel::from(rows)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::platform::WindowEvent;
    use std::{cell::RefCell, rc::Rc, time::Duration};

    fn press(ui: &Postroom, key: &str) {
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(32));
    }

    fn tab_to(ui: &Postroom, label: &str) {
        // Bound the walk to the sidebar. A new filter should not silently
        // redirect the shortcut to a different control.
        for _ in 0..10 {
            press(ui, "\t");
            let focus = i_slint_core::window::WindowInner::from_pub(ui.window())
                .focus_item
                .borrow()
                .upgrade();
            if focus
                .and_then(|item| {
                    item.accessible_string_property(
                        i_slint_core::accessibility::AccessibleStringProperty::Label,
                    )
                })
                .as_deref()
                == Some(label)
            {
                return;
            }
        }
        panic!("Tab did not reach {label} within the sidebar");
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered sidebar controls"]
    fn sidebar_unread_filter_keeps_the_read_room_until_leaving() {
        use crate::RoomRow;
        use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
        use slint::platform::PointerEventButton;

        assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.on_filter_rooms(crate::filter_rooms);
        let weak = ui.as_weak();
        ui.on_select_room(move |id| {
            let ui = weak.unwrap();
            let rooms = ui.get_rooms();
            for index in 0..rooms.row_count() {
                let mut row = rooms.row_data(index).unwrap();
                let selected = row.id == id;
                if row.selected != selected {
                    row.selected = selected;
                    rooms.set_row_data(index, row);
                }
            }
            ui.set_selected_room(id);
        });

        let room = |name: &str, unread| RoomRow {
            id: name.into(),
            name: name.into(),
            unread,
            selected: name == "Engineering",
            ..RoomRow::default()
        };
        let rooms = Rc::new(VecModel::from(vec![
            room("Engineering", 1),
            room("Support", 2),
        ]));
        ui.set_rooms(ModelRc::from(rooms.clone()));
        ui.set_selected_room("Engineering".into());
        ui.window().set_size(slint::PhysicalSize::new(1180, 700));
        ui.show().unwrap();
        ui.set_signed_in(true);
        mock_elapsed_time(Duration::from_millis(32));

        let count_rows = |name| {
            ElementHandle::find_by_accessible_label(&ui, name)
                .filter(|item| item.accessible_role() == Some(AccessibleRole::ListItem))
                .count()
        };
        let click = |name, role| {
            ElementHandle::find_by_accessible_label(&ui, name)
                .find(|item| item.accessible_role() == Some(role))
                .unwrap()
                .mock_single_click(PointerEventButton::Left);
            mock_elapsed_time(Duration::from_millis(32));
        };

        click("All conversations", AccessibleRole::Button);
        press(&ui, "\t");
        press(&ui, "\n");
        assert!(ui.get_unread_only());

        rooms.set_row_data(0, room("Engineering", 0));
        mock_elapsed_time(Duration::from_millis(32));
        assert_eq!(count_rows("Engineering"), 1);

        click("Support", AccessibleRole::ListItem);
        assert_eq!(ui.get_selected_room(), "Support");
        assert_eq!(count_rows("Engineering"), 0);

        click("Unread conversations", AccessibleRole::Button);
        press(&ui, "\u{19}"); // Backtab
        press(&ui, " ");
        assert!(!ui.get_unread_only());
        assert_eq!(count_rows("Engineering"), 1);
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered sidebar controls"]
    fn sidebar_mentions_filter_combines_favorites_search_and_server_counts() {
        use crate::controller::RoomLine;
        use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
        use slint::platform::PointerEventButton;

        assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.on_filter_rooms(crate::filter_rooms);
        let mut view = Snapshot {
            rooms: [
                ("notice", "Build announce", 4, 1),
                ("open", "Build current", 3, 0),
                ("logs", "Build logs", 7, 0),
                ("plan", "Build plan", 5, 2),
                ("other", "Office news", 6, 3),
            ]
            .into_iter()
            .map(|(id, name, unread, mentions)| RoomLine {
                id: id.into(),
                name: name.into(),
                detail: "Shared channel".into(),
                unread,
                mentions,
                last_post_at: 0,
                direct: false,
            })
            .collect(),
            favorites: vec!["plan".into(), "other".into()],
            ..Snapshot::default()
        };
        view.selection.room = Some("open".into());
        ui.set_rooms(ModelRc::new(VecModel::from(crate::sidebar_rows(&view))));
        ui.set_selected_room("open".into());
        ui.window().set_size(slint::PhysicalSize::new(1180, 700));
        ui.show().unwrap();
        ui.set_signed_in(true);
        let chosen = Rc::new(RefCell::new(Vec::new()));
        let observed = chosen.clone();
        ui.on_select_room(move |id| observed.borrow_mut().push(id.to_string()));

        let settle = || mock_elapsed_time(Duration::from_millis(32));
        let find = |name, role| {
            ElementHandle::find_by_accessible_label(&ui, name)
                .filter(move |item| item.accessible_role() == Some(role))
                .collect::<Vec<_>>()
        };
        let rows = |name| find(name, AccessibleRole::ListItem);
        let click = |item: &ElementHandle| {
            item.mock_single_click(PointerEventButton::Left);
            settle();
        };
        settle();
        click(&find("Unread conversations", AccessibleRole::Button)[0]);
        press(&ui, "\t");
        press(&ui, "\n");
        assert!(ui.get_mentions_only());
        assert!(!ui.get_unread_only());
        assert_eq!(rows("Office news").len(), 1);

        tab_to(&ui, "Channel search");
        press(&ui, "BUILD");
        assert_eq!(ui.get_room_query(), "BUILD");
        assert!(rows("Office news").is_empty());
        assert!(rows("Build logs").is_empty());
        assert_eq!(rows("Build current").len(), 1);
        assert_eq!(find("Favorites", AccessibleRole::Text).len(), 1);
        let plan = rows("Build plan");
        assert_eq!(plan.len(), 1);
        assert!(plan[0].absolute_position().y < rows("Build announce")[0].absolute_position().y);
        assert_eq!(
            plan[0].accessible_description().unwrap(),
            "2 mentions. 5 unread. Shared channel"
        );
        click(&plan[0]);
        assert_eq!(&*chosen.borrow(), &["plan"]);

        let before = view.clone();
        view.selection.room = Some("plan".into());
        let plan = view
            .rooms
            .iter_mut()
            .find(|room| room.id == "plan")
            .unwrap();
        plan.mentions = 0;
        plan.unread = 0;
        ui.set_selected_room("plan".into());
        crate::update_sidebar_rooms(&ui, &before, &view);
        settle();
        assert!(rows("Build current").is_empty());
        assert_eq!(rows("Build plan").len(), 1);

        click(&rows("Build announce")[0]);
        assert_eq!(&*chosen.borrow(), &["plan", "notice"]);
        let before = view.clone();
        view.selection.room = Some("notice".into());
        ui.set_selected_room("notice".into());
        crate::update_sidebar_rooms(&ui, &before, &view);
        settle();
        assert!(rows("Build plan").is_empty());
        assert!(find("Favorites", AccessibleRole::Text).is_empty());

        click(&find("Unread conversations", AccessibleRole::Button)[0]);
        assert!(!ui.get_mentions_only());
        assert_eq!(rows("Build logs").len(), 1);
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered sidebar controls"]
    fn sidebar_activity_filter_works_with_keyboard_in_short_windows() {
        use crate::{AppearanceSettings, Navigation, RoomRow, Visibility, controller::RoomLine};
        use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
        use slint::platform::PointerEventButton;

        assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
        i_slint_backend_testing::init_no_event_loop();
        for (width, theme) in [(640, "dark"), (1180, "light")] {
            let ui = Postroom::new().unwrap();
            let state = Ui::default();
            let navigation = Navigation::default();
            let visibility = Visibility::default();
            crate::wire_sidebar_activity(&ui, &state);
            ui.on_filter_rooms(crate::filter_rooms);
            ui.set_rooms(ModelRc::new(VecModel::<RoomRow>::default()));
            ui.global::<AppearanceSettings>().set_theme(theme.into());
            let now = chrono::Utc::now().timestamp_millis();
            let mut view = Snapshot {
                epoch: 1,
                signed_in: true,
                favorites: vec!["favorite".into(), "favorite".into()],
                rooms: [
                    ("old", "Build archive", 0),
                    ("selected", "Build current", 0),
                    ("latest", "Office", now - 30_000),
                    ("favorite", "Build favorite", now - 60_000),
                ]
                .into_iter()
                .map(|(id, name, last_post_at)| RoomLine {
                    id: id.into(),
                    name: name.into(),
                    detail: String::new(),
                    unread: 0,
                    mentions: 0,
                    direct: false,
                    last_post_at,
                })
                .collect(),
                ..Snapshot::default()
            };
            view.selection.room = Some("selected".into());
            let show = |view| {
                crate::render(
                    &ui,
                    &state,
                    &navigation,
                    &visibility,
                    std::sync::Arc::new(view),
                )
            };
            ui.window().set_size(slint::PhysicalSize::new(width, 500));
            show(view.clone());
            ui.show().unwrap();
            ui.window()
                .dispatch_event(WindowEvent::WindowActiveChanged(true));
            mock_elapsed_time(Duration::from_millis(32));

            let button = |label| {
                ElementHandle::find_by_accessible_label(&ui, label)
                    .find(|item| item.accessible_role() == Some(AccessibleRole::Button))
                    .unwrap_or_else(|| panic!("missing {label} at {width}px"))
            };
            let click = |label| {
                button(label).mock_single_click(PointerEventButton::Left);
                mock_elapsed_time(Duration::from_millis(32));
            };
            let count_rows = |name| {
                ElementHandle::find_by_accessible_label(&ui, name)
                    .filter(|item| item.accessible_role() == Some(AccessibleRole::ListItem))
                    .count()
            };
            if width == 640 {
                click("Channels");
            }
            click("Mentions");
            press(&ui, "\t");
            press(&ui, "\n");
            assert!(ui.get_activity_only() && !ui.get_mentions_only() && !ui.get_unread_only());
            assert_eq!(button("Recent activity").accessible_checked(), Some(true));
            assert!(button("Recent activity").size().width >= 44.0);
            assert_eq!(
                ui.get_activity_rooms()
                    .iter()
                    .map(|row| row.id.to_string())
                    .collect::<Vec<_>>(),
                ["favorite", "latest", "selected"]
            );
            assert_eq!(count_rows("Build favorite"), 1);
            assert_eq!(count_rows("Build current"), 1);

            press(&ui, "\t");
            press(&ui, "BUILD");
            assert_eq!(ui.get_room_query(), "BUILD");
            assert_eq!(count_rows("Office"), 0);
            assert_eq!(count_rows("Build archive"), 0);
            assert_eq!(count_rows("Build current"), 1);

            view.rooms.retain(|room| room.id != "favorite");
            view.membership_revision += 1;
            std::sync::Arc::make_mut(&mut view.denied_rooms)
                .insert("favorite".into(), "team".into());
            show(view.clone());
            mock_elapsed_time(Duration::from_millis(32));
            assert_eq!(count_rows("Build favorite"), 0);

            click("All conversations");
            assert_eq!(button("All conversations").accessible_checked(), Some(true));
            assert!(!ui.get_activity_only());
            assert_eq!(count_rows("Build archive"), 1);
            click("Recent activity");
            show(Snapshot {
                epoch: 2,
                ..Snapshot::default()
            });
            assert!(!ui.get_activity_only());
            assert_eq!(ui.get_activity_rooms().row_count(), 0);
            ui.hide().unwrap();
        }
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered sidebar controls"]
    fn sidebar_favorites_accept_keyboard_and_pointer_without_replacing_the_draft() {
        use crate::RoomRow;
        use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
        use slint::platform::PointerEventButton;

        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.on_filter_rooms(crate::filter_rooms);
        let rooms = Rc::new(VecModel::from(vec![RoomRow {
            id: "room".into(),
            name: "Engineering".into(),
            ..RoomRow::default()
        }]));
        ui.set_rooms(ModelRc::from(rooms.clone()));
        ui.set_selected_room("room".into());
        ui.set_selected_team("team".into());
        ui.set_can_favorite(true);
        ui.set_draft("Keep this draft".into());
        ui.window().set_size(slint::PhysicalSize::new(1180, 700));
        ui.show().unwrap();
        ui.set_signed_in(true);
        mock_elapsed_time(Duration::from_millis(32));

        let requests = Rc::new(RefCell::new(Vec::new()));
        ui.on_set_favorite({
            let requests = requests.clone();
            move |room, favorite| requests.borrow_mut().push((room, favorite))
        });
        let element = |label, role| {
            ElementHandle::find_by_accessible_label(&ui, label)
                .find(|item| item.accessible_role() == Some(role))
                .unwrap()
        };

        element("All conversations", AccessibleRole::Button)
            .mock_single_click(PointerEventButton::Left);
        tab_to(&ui, "Add to Favorites");
        press(&ui, " ");
        assert_eq!(&*requests.borrow(), &[("room".into(), true)]);
        assert!(!ui.get_selected_favorite());

        let mut room = rooms.row_data(0).unwrap();
        room.favorite = true;
        rooms.set_row_data(0, room);
        ui.set_selected_favorite(true);
        mock_elapsed_time(Duration::from_millis(32));
        element("Favorites", AccessibleRole::Text);
        element("Remove from Favorites", AccessibleRole::Button)
            .mock_single_click(PointerEventButton::Left);
        assert_eq!(
            &*requests.borrow(),
            &[("room".into(), true), ("room".into(), false)]
        );
        assert_eq!(ui.get_selected_room(), "room");
        assert_eq!(ui.get_draft(), "Keep this draft");
        assert_eq!(
            ElementHandle::find_by_accessible_label(&ui, "Engineering")
                .filter(|item| item.accessible_role() == Some(AccessibleRole::ListItem))
                .count(),
            1
        );
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered sidebar controls"]
    fn sidebar_unread_favorites_keep_keyboard_focus_on_the_selected_room() {
        use crate::controller::RoomLine;
        use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
        use slint::platform::PointerEventButton;

        assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.on_filter_rooms(crate::filter_rooms);
        let mut view = Snapshot {
            rooms: ["B", "C", "A"]
                .into_iter()
                .map(|id| RoomLine {
                    id: id.into(),
                    name: id.into(),
                    detail: String::new(),
                    unread: 1,
                    mentions: 0,
                    last_post_at: 0,
                    direct: false,
                })
                .collect(),
            favorites: vec!["A".into()],
            ..Snapshot::default()
        };
        view.selection.room = Some("A".into());
        ui.set_rooms(ModelRc::new(VecModel::from(crate::sidebar_rows(&view))));
        ui.set_selected_team("team".into());
        ui.set_selected_room("A".into());
        ui.set_can_favorite(true);
        ui.set_selected_favorite(true);

        let selected = Rc::new(RefCell::new(Vec::new()));
        ui.on_select_room({
            let selected = selected.clone();
            move |id| selected.borrow_mut().push(id)
        });
        ui.window().set_size(slint::PhysicalSize::new(1180, 700));
        ui.show().unwrap();
        ui.set_signed_in(true);
        mock_elapsed_time(Duration::from_millis(32));

        let elements = |name, role| {
            ElementHandle::find_by_accessible_label(&ui, name)
                .filter(move |item| item.accessible_role() == Some(role))
                .collect::<Vec<_>>()
        };
        elements("Unread conversations", AccessibleRole::Button)[0]
            .mock_single_click(PointerEventButton::Left);
        assert!(ui.get_unread_only());

        let before = view.clone();
        view.rooms
            .iter_mut()
            .find(|room| room.id == "A")
            .unwrap()
            .unread = 0;
        crate::update_sidebar_rooms(&ui, &before, &view);
        mock_elapsed_time(Duration::from_millis(32));

        let a = elements("A", AccessibleRole::ListItem);
        let b = elements("B", AccessibleRole::ListItem);
        let c = elements("C", AccessibleRole::ListItem);
        assert_eq!([a.len(), b.len(), c.len()], [1, 1, 1]);
        assert_eq!(elements("Favorites", AccessibleRole::Text).len(), 1);
        assert!(a[0].absolute_position().y < b[0].absolute_position().y);
        assert!(b[0].absolute_position().y < c[0].absolute_position().y);

        a[0].mock_single_click(PointerEventButton::Left);
        mock_elapsed_time(Duration::from_millis(32));
        assert_eq!(&*selected.borrow(), &["A"]);
        press(&ui, "\t");
        press(&ui, "\n");
        assert_eq!(&*selected.borrow(), &["A", "B"]);

        // The real callback sends the navigation intent to the controller, then
        // the UI applies the selected room when its updated snapshot arrives.
        ui.set_selected_room("B".into());
        ui.set_selected_favorite(false);
        let before = view.clone();
        view.selection.room = Some("B".into());
        crate::update_sidebar_rooms(&ui, &before, &view);
        mock_elapsed_time(Duration::from_millis(64));
        assert!(elements("A", AccessibleRole::ListItem).is_empty());
        assert!(elements("Favorites", AccessibleRole::Text).is_empty());
        assert_eq!(elements("B", AccessibleRole::ListItem).len(), 1);
        assert_eq!(elements("C", AccessibleRole::ListItem).len(), 1);

        press(&ui, "\n");
        assert_eq!(&*selected.borrow(), &["A", "B", "B"]);
    }

    #[test]
    fn members_panel_only_exposes_actions_granted_for_the_target() {
        use crate::controller::channel_directory::Panel;
        use mm_client::{Me, RosterMember};

        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        let ordinary = Snapshot {
            account: "fixture".into(),
            channel_panel: Panel {
                page: Page::Members,
                can_leave: true,
                members: ["fixture", "colleague"]
                    .into_iter()
                    .map(|name| RosterMember {
                        user: Me {
                            id: name.into(),
                            username: name.into(),
                        },
                        admin: false,
                        guest: false,
                        bot: false,
                    })
                    .collect(),
                ..Panel::default()
            },
            ..Snapshot::default()
        };
        render(&ui, &ordinary, &Snapshot::default());
        let target = ui.global::<ChannelDirectory>();
        assert!(target.get_can_leave());
        assert!(!target.get_can_add());
        let colleague = target.get_rows().row_data(1).unwrap();
        assert!(!colleague.can_remove && !colleague.can_change_role);
        assert!(colleague.action.is_empty());

        let mut role_manager = ordinary.clone();
        role_manager.channel_panel.permissions.manage_roles = true;
        render(&ui, &role_manager, &ordinary);
        let self_row = target.get_rows().row_data(0).unwrap();
        assert!(!self_row.can_remove && !self_row.can_change_role);
        let colleague = target.get_rows().row_data(1).unwrap();
        assert!(!colleague.can_remove && colleague.can_change_role);
        assert!(!target.get_can_add());

        let mut membership_manager = ordinary.clone();
        membership_manager.channel_panel.permissions.manage_members = true;
        render(&ui, &membership_manager, &role_manager);
        let colleague = target.get_rows().row_data(1).unwrap();
        assert!(colleague.can_remove && !colleague.can_change_role);
        assert!(target.get_can_add());
    }

    #[test]
    fn channel_info_clears_text_and_action_when_access_is_revoked() {
        use crate::controller::{
            RoomLine,
            channel_directory::{ChannelInfo, Panel},
        };

        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        let directory = ui.global::<ChannelDirectory>();
        let mut view = Snapshot::default();
        view.selection.room = Some("room".into());
        view.rooms.push(RoomLine {
            id: "room".into(),
            name: "Room".into(),
            detail: String::new(),
            unread: 0,
            mentions: 0,
            last_post_at: 0,
            direct: false,
        });
        view.channel_panel = Panel {
            page: Page::Info,
            info: Some(ChannelInfo {
                name: "Room".into(),
                header: "Первая строка\n  вторая".into(),
                purpose: "Full description".into(),
                visibility: mm_client::ChannelVisibility::Private,
                muted: None,
            }),
            ..Panel::default()
        };
        render(&ui, &view, &Snapshot::default());
        assert!(directory.get_info_available());
        assert_eq!(directory.get_page(), "info");
        assert!(directory.get_info().private_channel);
        assert_eq!(directory.get_info().header, "Первая строка\n  вторая");
        assert_eq!(directory.get_info().purpose, "Full description");

        let mut revoked = view.clone();
        revoked.channel_panel = Panel::default();
        std::sync::Arc::make_mut(&mut revoked.denied_rooms).insert("room".into(), "team".into());
        render(&ui, &revoked, &view);
        assert!(!directory.get_info_available());
        assert_eq!(directory.get_page(), "");
        assert!(!directory.get_info().ready);
        assert!(directory.get_info().header.is_empty() && directory.get_info().purpose.is_empty());
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered channel controls"]
    fn channel_info_mute_actions_track_the_rendered_room_and_confirmed_state() {
        use crate::controller::channel_directory::{ChannelInfo, Panel};
        use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
        use slint::platform::PointerEventButton;
        use std::sync::Arc;

        assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.window().set_size(slint::PhysicalSize::new(640, 500));
        let state = Ui::default();
        let (sender, mut commands) = tokio::sync::mpsc::unbounded_channel();
        wire(&ui, &state, &sender);
        let mut view = Snapshot::default();
        view.signed_in = true;
        view.epoch = 5;
        view.intent = 1;
        view.selection.room = Some("first".into());
        view.channel_panel = Panel {
            page: Page::Info,
            info: Some(ChannelInfo {
                name: "Shared name".into(),
                header: String::new(),
                purpose: String::new(),
                visibility: mm_client::ChannelVisibility::Public,
                muted: Some(false),
            }),
            ..Panel::default()
        };
        let install = |view: &Snapshot, old: &Snapshot| {
            state.lock().unwrap().view = Arc::new(view.clone());
            render(&ui, view, old);
            mock_elapsed_time(Duration::from_millis(32));
        };
        ui.set_signed_in(true);
        ui.show().unwrap();
        ui.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        install(&view, &Snapshot::default());
        let mute_button = |label| {
            ElementHandle::find_by_accessible_label(&ui, label)
                .find(|item| item.accessible_role() == Some(AccessibleRole::Button))
                .unwrap()
        };
        mute_button("Mute channel").mock_single_click(PointerEventButton::Left);
        assert!(
            matches!(commands.try_recv(), Ok(Command::Channel(5, 1, Action::SetMuted(room, true))) if room == "first")
        );
        let directory = ui.global::<ChannelDirectory>();
        assert!(!directory.get_info().muted);

        let unmuted = view.clone();
        view.channel_panel.info.as_mut().unwrap().muted = Some(true);
        install(&view, &unmuted);
        assert!(mute_button("Unmute channel").size().height >= 32.0);
        press(&ui, " ");
        assert!(
            matches!(commands.try_recv(), Ok(Command::Channel(5, 1, Action::SetMuted(room, false))) if room == "first")
        );

        let before = view.clone();
        view.intent = 2;
        view.selection.room = Some("second".into());
        install(&view, &before);
        mute_button("Unmute channel").mock_single_click(PointerEventButton::Left);
        assert!(
            matches!(commands.try_recv(), Ok(Command::Channel(5, 2, Action::SetMuted(room, false))) if room == "second")
        );

        let before = view.clone();
        view.channel_panel = Panel::default();
        install(&view, &before);
        assert!(!directory.get_info().mute_known && directory.get_info().room_id.is_empty());
        ui.hide().unwrap();
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered channel controls"]
    fn channel_details_editor_keyboard_and_retry_at_minimum_size() {
        use crate::controller::channel_directory::{ChannelInfo, Panel};
        use i_slint_backend_testing::{ElementHandle, mock_elapsed_time};
        use slint::platform::Key;
        use std::sync::Arc;

        assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.window().set_size(slint::PhysicalSize::new(640, 500));
        let state = Ui::default();
        let (sender, mut commands) = tokio::sync::mpsc::unbounded_channel();
        wire(&ui, &state, &sender);
        let mut view = Snapshot::default();
        view.signed_in = true;
        view.epoch = 2;
        view.intent = 7;
        view.selection.room = Some("room".into());
        view.channel_panel = Panel {
            page: Page::Info,
            info: Some(ChannelInfo {
                name: "Fixture channel".into(),
                header: "Original header".into(),
                purpose: "A long description. ".repeat(12),
                visibility: mm_client::ChannelVisibility::Private,
                muted: None,
            }),
            ..Panel::default()
        };
        let install = |view: &Snapshot, old: &Snapshot| {
            state.lock().unwrap().view = Arc::new(view.clone());
            render(&ui, view, old);
            mock_elapsed_time(Duration::from_millis(32));
        };
        ui.set_signed_in(true);
        ui.show().unwrap();
        ui.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        install(&view, &Snapshot::default());

        let enter: slint::SharedString = Key::Return.into();
        tab_to(&ui, "Edit channel details");
        press(&ui, enter.as_str());
        assert!(matches!(commands.try_recv(),
            Ok(Command::Channel(2, 7, Action::EditInfo(room))) if room == "room"));

        let before = view.clone();
        view.channel_panel.info_edit = InfoEdit::Editing;
        view.channel_panel.info_edit_id = Some(11);
        view.channel_panel.info_save_revision = Some(12);
        install(&view, &before);
        // The conditional editor is mounted on the next Slint update. Let
        // its initial focus timer run before dispatching a real keystroke.
        mock_elapsed_time(Duration::from_millis(32));
        press(&ui, "!");
        let save = ElementHandle::find_by_accessible_label(&ui, "Save channel details")
            .next()
            .unwrap();
        assert_eq!(
            save.accessible_enabled(),
            Some(true),
            "typing into the newly mounted header must enable saving"
        );
        tab_to(&ui, "Save channel details");
        assert!(save.absolute_position().y >= 0.0);
        assert!(save.absolute_position().y + save.size().height <= 500.0);
        press(&ui, enter.as_str());
        let Ok(Command::Channel(2, 7, Action::SaveInfo(room, 12, typed))) = commands.try_recv()
        else {
            panic!("Save must send the editor contents");
        };
        assert_eq!(room, "room");
        assert_eq!(typed.header.replace('!', ""), "Original header");
        assert!(typed.header.contains('!'));
        assert_eq!(typed.purpose, "A long description. ".repeat(12));

        let before = view.clone();
        view.channel_panel.error = "Mattermost denied access to that operation.".into();
        install(&view, &before);
        press(&ui, enter.as_str());
        assert!(matches!(commands.try_recv(),
            Ok(Command::Channel(2, 7, Action::SaveInfo(room, 12, again))) if room == "room" && again == typed));

        tab_to(&ui, "Channel description");
        press(&ui, "×");
        let directory = ui.global::<ChannelDirectory>();
        let edited_purpose = directory.get_info_draft_purpose();
        assert!(edited_purpose.contains('×'));

        let before = view.clone();
        let saved_info = view.channel_panel.info.take().unwrap();
        view.membership_revision += 1;
        view.channel_panel.loading = true;
        view.channel_panel.info_edit = InfoEdit::Checking;
        view.channel_panel.info_save_revision = None;
        install(&view, &before);
        assert!(!directory.get_info().ready);
        assert!(
            ElementHandle::find_by_accessible_label(&ui, "Channel header")
                .next()
                .is_none()
        );
        assert!(
            ElementHandle::find_by_accessible_label(&ui, "Save channel details")
                .next()
                .is_none()
        );
        assert_eq!(directory.get_info_draft_header().as_str(), typed.header);

        let before = view.clone();
        view.channel_panel.info = Some(saved_info);
        view.channel_panel.error.clear();
        view.channel_panel.loading = false;
        view.channel_panel.info_edit = InfoEdit::Editing;
        view.channel_panel.info_save_revision = Some(15);
        install(&view, &before);
        mock_elapsed_time(Duration::from_millis(32));
        tab_to(&ui, "Save channel details");
        press(&ui, enter.as_str());
        assert!(matches!(commands.try_recv(),
            Ok(Command::Channel(2, 7, Action::SaveInfo(room, 15, again)))
                if room == "room" && again.header == typed.header && again.purpose == edited_purpose.as_str()));

        let before = view.clone();
        view.channel_panel = Panel::default();
        view.selection.room = Some("other".into());
        view.intent += 1;
        install(&view, &before);
        assert!(
            ElementHandle::find_by_accessible_label(&ui, "Save channel details")
                .next()
                .is_none()
        );
        assert!(!directory.get_info().ready);
        assert!(directory.get_info_draft_key().is_empty());
        assert!(
            directory.get_info_draft_header().is_empty()
                && directory.get_info_draft_purpose().is_empty()
        );
        ui.hide().unwrap();
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered channel controls"]
    fn channel_info_fits_short_content_and_scrolls_long_details_at_minimum_size() {
        use crate::{AppearanceSettings, ChannelDetails};
        use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
        use slint::platform::Key;

        assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.window().set_size(slint::PhysicalSize::new(640, 500));
        ui.set_signed_in(true);
        ui.show().unwrap();
        ui.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        let directory = ui.global::<ChannelDirectory>();
        let tick = || mock_elapsed_time(Duration::from_millis(32));
        let item = |label, role| {
            ElementHandle::find_by_accessible_label(&ui, label)
                .find(|item| item.accessible_role() == Some(role))
                .unwrap_or_else(|| panic!("missing {label}"))
        };
        let focus_label = || {
            i_slint_core::window::WindowInner::from_pub(ui.window())
                .focus_item
                .borrow()
                .upgrade()
                .expect("channel panel should hold focus")
                .accessible_string_property(
                    i_slint_core::accessibility::AccessibleStringProperty::Label,
                )
                .unwrap_or_default()
        };
        let page = |key: Key| {
            let key: slint::SharedString = key.into();
            press(&ui, key.as_str());
        };
        for (lang, theme, close, status, action, group) in [
            (
                "en",
                "light",
                "Close channel panel",
                "Channel muted",
                "Unmute channel",
                "Channel details",
            ),
            (
                "ru",
                "dark",
                "Закрыть панель канала",
                "Канал приглушён",
                "Вернуть обычный режим",
                "О канале",
            ),
        ] {
            slint::select_bundled_translation(lang).unwrap();
            ui.global::<AppearanceSettings>().set_theme(theme.into());
            let details = ChannelDetails {
                ready: true,
                name: "Fixture channel".into(),
                header: "Short header".into(),
                purpose: "Short purpose".into(),
                room_id: "fixture".into(),
                mute_known: true,
                muted: true,
                ..ChannelDetails::default()
            };
            directory.set_context_name(details.name.clone());
            directory.set_info(details.clone());
            directory.set_page("info".into());
            tick();
            assert_eq!(focus_label(), close);
            let close_button = item(close, AccessibleRole::Button);
            assert!(close_button.size().width <= 112.0, "{lang} close button");
            assert_eq!(
                ElementHandle::find_by_accessible_label(&ui, &details.name)
                    .filter(|item| item.accessible_role() == Some(AccessibleRole::Text))
                    .count(),
                1,
                "{lang} duplicate channel name"
            );
            let close_pos = close_button.absolute_position();
            let name = item("Fixture channel", AccessibleRole::Text);
            let name_y = name.absolute_position().y;
            let top_gap = name_y - close_pos.y - close_button.size().height;
            assert!((0.0..=24.0).contains(&top_gap), "{lang} top gap {top_gap}");
            let mute = item(action, AccessibleRole::Button);
            let mute_pos = mute.absolute_position();
            let status = item(status, AccessibleRole::Text);
            let gap = mute_pos.x - (status.absolute_position().x + status.size().width);
            assert!((0.0..=16.0).contains(&gap), "{lang} mute gap {gap}");
            assert!(
                mute_pos.x + mute.size().width + 16.0 < close_pos.x + close_button.size().width
            );
            assert!(mute_pos.y + mute.size().height - close_pos.y < 390.0);

            directory.set_info(ChannelDetails {
                header: "Длинный заголовок канала. ".repeat(25).into(),
                purpose: "Многострочное описание канала.\n".repeat(30).into(),
                ..details
            });
            tick();
            let long_name = item("Fixture channel", AccessibleRole::Text);
            let top = long_name.absolute_position().y;
            let mute = item(action, AccessibleRole::Button);
            let pos = mute.absolute_position();
            let size = mute.size();
            assert!(pos.x >= 0.0 && pos.x + size.width < 640.0);
            assert!(pos.y >= 0.0 && pos.y + size.height < 500.0 && size.height >= 32.0);
            press(&ui, "\t");
            assert_eq!(focus_label(), group);
            page(Key::PageDown);
            assert!(long_name.absolute_position().y < top);
            page(Key::PageUp);
            assert!((long_name.absolute_position().y - top).abs() < 1.0);
            press(&ui, "\t");
            assert_eq!(focus_label(), action);
            directory.set_page("".into());
            tick();
        }
        slint::select_bundled_translation("en").unwrap();
        ui.hide().unwrap();
    }

    #[test]
    fn keyboard_search_and_escape_work_in_compact_and_wide_windows() {
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.show().unwrap();
        ui.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        ui.set_signed_in(true);
        ui.set_selected_team("fixture-team".into());
        ui.set_selected_room("fixture-room".into());
        let directory = ui.global::<ChannelDirectory>();
        let weak = ui.as_weak();
        directory.on_show(move |page| weak.unwrap().global::<ChannelDirectory>().set_page(page));

        let term = Rc::new(RefCell::new(String::new()));
        let observed = term.clone();
        directory.on_search(move |query| *observed.borrow_mut() = query.into());

        for width in [680, 1180] {
            ui.window().set_size(slint::PhysicalSize::new(width, 570));
            term.borrow_mut().clear();
            directory.invoke_show("browse".into());
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(32));
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(32));
            assert_eq!(directory.get_page(), "browse");
            assert!(!ui.get_channel_readable());

            press(&ui, "p");
            press(&ui, "\n");
            assert_eq!(term.borrow().as_str(), "p", "window width {width}");
            // Verify the keyboard can leave and return to the search field.
            press(&ui, "\t");
            ui.window().dispatch_event(WindowEvent::KeyPressed {
                text: "\u{10}".into(),
            });
            press(&ui, "\t");
            ui.window().dispatch_event(WindowEvent::KeyReleased {
                text: "\u{10}".into(),
            });
            press(&ui, "\u{f72b}"); // End, after refocus selects the existing query.
            press(&ui, "q");
            press(&ui, "\n");
            assert_eq!(term.borrow().as_str(), "pq", "window width {width}");
            assert!(
                ui.get_draft().is_empty(),
                "Tab entered the channel composer"
            );
            press(&ui, "\u{1b}");
            assert_eq!(directory.get_page(), "");
        }
        ui.hide().unwrap();
    }
}
