use crate::{
    Command, ForwardRow, Navigation, PostActions, PostLinks, Postroom, Sender, Snapshot, Ui,
    Visibility,
    controller::forward::{Action, Gate, Issue, Origin, Source},
};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::sync::{Arc, atomic::Ordering};

pub(crate) struct Active {
    serial: u64,
    origin: Origin,
    gate: Arc<Gate>,
    target: String,
}

pub(crate) fn wire(
    ui: &Postroom,
    state: &Ui,
    commands: &Sender,
    navigation: &Navigation,
    visibility: &Visibility,
) {
    let links = ui.global::<PostLinks>();
    links.on_forward_message({
        let (window, state, commands, navigation, visibility) = (
            ui.as_weak(),
            state.clone(),
            commands.clone(),
            navigation.clone(),
            visibility.clone(),
        );
        move |source, id, access, body| {
            let (Some(ui), Some(source_kind)) = (window.upgrade(), parse(source.as_str())) else {
                return;
            };
            if access != ui.global::<PostActions>().get_access_revision()
                || ui.get_forward_open()
                || ui.get_reading_open()
                || !ui.invoke_can_read_message(source)
            {
                return;
            }
            let mut state = state.lock().unwrap();
            let view = &state.view;
            let origin = Origin {
                source: source_kind,
                id: id.to_string(),
                epoch: view.epoch,
                intent: view.intent,
                membership: view.membership_revision,
                selection: view.selection.clone(),
            };
            let intent = navigation.load(Ordering::Acquire);
            if id.is_empty()
                || !origin.matches(view, intent)
                || origin
                    .visible_post(view)
                    .is_none_or(|post| post.body != body.as_str())
            {
                return;
            }
            if let Some(previous) = state.forward.take() {
                previous.gate.cancel();
            }
            state.forward_serial = state.forward_serial.wrapping_add(1);
            let serial = state.forward_serial;
            let gate = Arc::new(Gate::default());
            if commands
                .send(Command::Forward(Action::Open(
                    serial,
                    origin.clone(),
                    gate.clone(),
                )))
                .is_ok()
            {
                state.forward = Some(Active {
                    serial,
                    origin,
                    gate,
                    target: String::new(),
                });
                *visibility.lock().unwrap() = None;
            }
        }
    });
    ui.on_confirm_forward({
        let (window, state, commands, navigation) = (
            ui.as_weak(),
            state.clone(),
            commands.clone(),
            navigation.clone(),
        );
        move |target| {
            let Some(ui) = window.upgrade() else { return };
            let mut state = state.lock().unwrap();
            let intent = navigation.load(Ordering::Acquire);
            let view = &state.view;
            let Some(active) = state.forward.as_ref().filter(|active| {
                current_window(&ui, &active.origin, view, intent)
                    && view.forward.id == active.serial
                    && !view.forward.busy
                    && view
                        .forward
                        .targets
                        .iter()
                        .any(|row| row.id == target.as_str())
            }) else {
                return;
            };
            if commands
                .send(Command::Forward(Action::Confirm(
                    active.serial,
                    target.to_string(),
                )))
                .is_ok()
            {
                state.forward.as_mut().unwrap().target = target.to_string();
                drop(state);
                ui.set_forward_busy(true);
            }
        }
    });
    ui.on_cancel_forward({
        let (window, state, commands) = (ui.as_weak(), state.clone(), commands.clone());
        move || {
            if let Some(active) = state.lock().unwrap().forward.take() {
                active.gate.cancel();
                let _ = commands.send(Command::Forward(Action::Cancel(active.serial)));
            }
            if let Some(ui) = window.upgrade() {
                ui.invoke_clear_forward();
            }
        }
    });
}

fn parse(source: &str) -> Option<Source> {
    match source {
        "channel" => Some(Source::Channel),
        "reply" => Some(Source::Reply),
        "parent" => Some(Source::Parent),
        _ => None,
    }
}

fn source_name(source: Source) -> &'static str {
    match source {
        Source::Channel => "channel",
        Source::Reply => "reply",
        Source::Parent => "parent",
    }
}

fn current_window(ui: &Postroom, origin: &Origin, view: &Snapshot, intent: u64) -> bool {
    let source = source_name(origin.source);
    origin.matches(view, intent)
        && !ui.get_reading_open()
        && ui.invoke_can_read_message(source.into())
}

pub(crate) fn close(ui: &Postroom) {
    ui.invoke_cancel_forward();
}

pub(crate) fn retire_pending(ui: &Postroom, state: &Ui, view: &Snapshot, intent: u64) {
    let retire = state
        .lock()
        .unwrap()
        .forward
        .as_ref()
        .is_some_and(|active| !active.gate.accepted() && !active.origin.matches(view, intent));
    if retire {
        close(ui);
    }
}

pub(crate) fn take_prepared(ui: &Postroom, state: &Ui, view: &Snapshot, intent: u64) -> bool {
    let prepared = state
        .lock()
        .unwrap()
        .forward
        .as_ref()
        .is_some_and(|active| {
            active.gate.accepted()
                && view.forward.id == active.serial
                && view.forward.prepared == Some(intent)
                && view.intent == intent
                && view.epoch == active.origin.epoch
                && view.signed_in
                && view.post_access_online
                && view.membership_revision == active.origin.membership
                && !view.denied_rooms.contains_key(&active.target)
                && view.selection.root.is_none()
                && view.selection.team == active.origin.selection.team
                && view.selection.room.as_deref() == Some(active.target.as_str())
        });
    if prepared {
        // Restore the popup's saved focus before replacing the source pane.
        close(ui);
    }
    prepared
}

pub(crate) fn render(ui: &Postroom, state: &Ui, old: &Snapshot, view: &Snapshot, intent: u64) {
    let state_guard = state.lock().unwrap();
    let Some(active) = state_guard.forward.as_ref() else {
        return;
    };
    let panel = &view.forward;
    let stale = !current_window(ui, &active.origin, view, intent)
        || (panel.id != active.serial && old.forward.id == active.serial);
    if stale {
        drop(state_guard);
        close(ui);
        return;
    }
    if panel.id != active.serial || (panel == &old.forward && ui.get_forward_open()) {
        return;
    }
    let source = source_name(active.origin.source);
    drop(state_guard);
    if panel.targets != old.forward.targets || !ui.get_forward_open() {
        ui.set_forward_rows(ModelRc::new(VecModel::from(
            panel
                .targets
                .iter()
                .map(|target| ForwardRow {
                    id: target.id.as_str().into(),
                    name: target.name.as_str().into(),
                    handle: target.handle.as_str().into(),
                })
                .collect::<Vec<_>>(),
        )));
    }
    ui.set_forward_busy(panel.busy);
    ui.set_forward_issue(match panel.issue {
        None => 0,
        Some(Issue::Access) => 1,
        Some(Issue::Changed) => 2,
        Some(Issue::Occupied) => 3,
        Some(Issue::Storage) => 4,
    });
    if !ui.get_forward_open() {
        ui.set_forward_source(source.into());
        ui.invoke_show_forward();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AppearanceSettings, PostLine, controller::RoomLine, post_row, workspace::Selection,
    };
    use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
    use mm_client::ForwardTarget;
    use slint::{
        SharedString,
        platform::{Key, PointerEventButton, WindowEvent},
    };
    use std::time::Duration;

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered forward controls"]
    fn forward_picker_uses_exact_keyboard_selection_and_restores_focus_on_cancel() {
        assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
        i_slint_backend_testing::init_no_event_loop();
        for (width, reply) in [(640, true), (1180, false)] {
            let ui = Postroom::new().unwrap();
            ui.global::<AppearanceSettings>()
                .set_theme(if reply { "dark" } else { "light" }.into());
            ui.window().set_size(slint::PhysicalSize::new(width, 700));
            ui.show().unwrap();
            ui.window()
                .dispatch_event(WindowEvent::WindowActiveChanged(true));
            ui.set_signed_in(true);
            ui.set_reader_access(true);
            ui.set_selected_room("source".into());
            ui.set_selected_team("team".into());
            let post = PostLine {
                id: "fixture-post".into(),
                author: "Fixture author".into(),
                body: "Original text".into(),
                time: Default::default(),
                initials: "F".into(),
                replies: 0,
                mine: false,
                pinned: false,
                edited: false,
                system: false,
                files: vec![],
                reactions: vec![],
            };
            let rows = ModelRc::new(VecModel::from(vec![post_row(&post)]));
            let mut view = Snapshot {
                signed_in: true,
                post_access_online: true,
                selection: Selection {
                    team: "team".into(),
                    room: Some("source".into()),
                    root: reply.then(|| "thread".into()),
                    revision: 1,
                },
                rooms: vec![RoomLine {
                    id: "source".into(),
                    name: "Source".into(),
                    detail: String::new(),
                    unread: 0,
                    mentions: 0,
                    last_post_at: 0,
                    direct: false,
                }],
                ..Default::default()
            };
            if reply {
                view.replies.push(post);
                ui.set_thread_root("thread".into());
                ui.set_replies(rows);
            } else {
                view.posts.push(post);
                ui.set_posts(rows);
            }
            let state = Ui::default();
            state.lock().unwrap().view = Arc::new(view.clone());
            let navigation = Navigation::default();
            let visibility = Visibility::default();
            let (commands, mut received) = tokio::sync::mpsc::unbounded_channel();
            wire(&ui, &state, &commands, &navigation, &visibility);
            let settle = || {
                for _ in 0..6 {
                    mock_elapsed_time(Duration::from_millis(35));
                }
            };
            let button = |label: &str| {
                ElementHandle::find_by_accessible_label(&ui, label)
                    .find(|element| element.accessible_role() == Some(AccessibleRole::Button))
            };
            let press = |text: SharedString| {
                ui.window()
                    .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
                ui.window()
                    .dispatch_event(WindowEvent::KeyReleased { text });
                settle();
            };
            let display_picker = || {
                button("Forward message link")
                    .unwrap()
                    .mock_single_click(PointerEventButton::Left);
                settle();
            };
            let mut load = |received: &mut tokio::sync::mpsc::UnboundedReceiver<Command>| {
                let Command::Forward(Action::Open(serial, origin, _)) =
                    received.try_recv().unwrap()
                else {
                    panic!("expected Forward Open");
                };
                assert_eq!(origin.id, "fixture-post");
                assert_eq!(
                    origin.source,
                    if reply {
                        Source::Reply
                    } else {
                        Source::Channel
                    }
                );
                // The repeated display name deliberately differs only by handle.
                view.forward.id = serial;
                view.forward.targets = Arc::new(vec![
                    ForwardTarget {
                        id: "first-id".into(),
                        name: "Same name".into(),
                        handle: "first".into(),
                    },
                    ForwardTarget {
                        id: "second-id".into(),
                        name: "Same name".into(),
                        handle: "second".into(),
                    },
                ]);
                let old =
                    std::mem::replace(&mut state.lock().unwrap().view, Arc::new(view.clone()));
                render(&ui, &state, &old, &view, 0);
                settle();
                assert!(ui.get_forward_open());
                assert!(!ui.get_channel_readable() && !ui.get_notification_thread_readable());
                serial
            };
            settle();
            button("More message actions by Fixture author")
                .unwrap()
                .mock_single_click(PointerEventButton::Left);
            settle();
            display_picker();
            let first = load(&mut received);
            press(Key::Escape.into());
            assert!(!ui.get_forward_open());
            assert!(
                matches!(received.try_recv(), Ok(Command::Forward(Action::Cancel(id))) if id == first)
            );

            press(Key::Return.into());
            display_picker();
            let second = load(&mut received);
            press(Key::DownArrow.into());
            press(Key::DownArrow.into());
            press(Key::Return.into());
            assert!(matches!(
                received.try_recv(), Ok(Command::Forward(Action::Confirm(id, target)))
                    if id == second && target == "second-id"
            ));
        }
    }
}
