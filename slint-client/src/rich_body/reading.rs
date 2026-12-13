use crate::controller::PostLine;
use crate::{Navigation, PostActions, PostLinks, PostRow, Postroom, Snapshot, Ui, Visibility};
use slint::{ComponentHandle, Model};
use std::sync::atomic::Ordering;

#[derive(Clone, Copy)]
enum Source {
    Channel,
    Reply,
    Parent,
}

impl Source {
    fn parse(source: &str) -> Option<Self> {
        match source {
            "channel" => Some(Self::Channel),
            "reply" => Some(Self::Reply),
            "parent" => Some(Self::Parent),
            _ => None,
        }
    }

    fn row(self, ui: &Postroom, id: &str) -> Option<PostRow> {
        match self {
            Self::Channel => ui.get_posts().iter().find(|row| row.id == id),
            Self::Reply => ui.get_replies().iter().find(|row| row.id == id),
            Self::Parent => Some(ui.get_thread_parent()).filter(|row| row.id == id),
        }
    }

    fn post<'a>(self, view: &'a Snapshot, id: &str) -> Option<&'a PostLine> {
        match self {
            Self::Channel => view.posts.iter().find(|post| post.id == id),
            Self::Reply => view
                .selection
                .root
                .as_ref()
                .and_then(|_| view.replies.iter().find(|post| post.id == id)),
            Self::Parent => view
                .thread_parent
                .as_ref()
                .filter(|post| post.id == id && view.selection.root.as_deref() == Some(id)),
        }
    }
}

fn allowed(view: &Snapshot, intent: u64) -> bool {
    view.signed_in
        && view.post_access_online
        && view.intent == intent
        && view.selection.room.as_ref().is_some_and(|id| {
            !view.denied_rooms.contains_key(id) && view.rooms.iter().any(|room| room.id == *id)
        })
}

fn same_body(post: &PostLine, row: &PostRow) -> bool {
    post.body.as_str() == row.body.as_str()
        && post.author.as_str() == row.author.as_str()
        && post.edited == row.edited
}

pub(crate) fn wire(ui: &Postroom, state: &Ui, navigation: &Navigation, visibility: &Visibility) {
    let weak = ui.as_weak();
    let (state, navigation, visibility) = (state.clone(), navigation.clone(), visibility.clone());
    ui.global::<PostLinks>()
        .on_read_message(move |source, id, revision, blocks| {
            let (Some(ui), Some(origin)) = (weak.upgrade(), Source::parse(source.as_str())) else {
                return;
            };
            if id.is_empty()
                || revision != ui.global::<PostActions>().get_access_revision()
                || !ui.invoke_can_read_message(source.clone())
            {
                return;
            }
            let view = state.lock().unwrap().view.clone();
            let intent = navigation.load(Ordering::Acquire);
            if !allowed(&view, intent) {
                return;
            }
            let (Some(row), Some(post)) = (
                origin.row(&ui, id.as_str()),
                origin.post(&view, id.as_str()),
            ) else {
                return;
            };
            if row.formatted != blocks
                || row.body.is_empty()
                || !same_body(post, &row)
                || navigation.load(Ordering::Acquire) != intent
            {
                return;
            }
            // An open-and-close between sampling ticks must still restart dwell.
            *visibility.lock().unwrap() = None;
            ui.invoke_show_reading_mode(row, source);
        });
}

pub(crate) fn should_close(ui: &Postroom, old: &Snapshot, next: &Snapshot, intent: u64) -> bool {
    if !ui.get_reading_open() {
        return false;
    }
    if !allowed(next, intent)
        || old.epoch != next.epoch
        || old.server != next.server
        || old.membership_revision != next.membership_revision
        || old.intent != next.intent
        || old.selection != next.selection
    {
        return true;
    }
    let row = ui.get_reading_post();
    Source::parse(ui.get_reading_source().as_str())
        .and_then(|source| source.post(next, row.id.as_str()))
        .is_none_or(|post| !same_body(post, &row))
}

pub(crate) fn close(ui: &Postroom) {
    if ui.get_reading_open() {
        ui.invoke_invalidate_reading_mode();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AppearanceSettings, PostRow, ReadingAnchor, RoomRow, TeamRow, controller::RoomLine,
    };
    use i_slint_backend_testing::{ElementHandle, mock_elapsed_time};
    use i_slint_core::with_existing_context;
    use slint::{
        ModelRc, SharedString, VecModel,
        platform::{Clipboard, Key, PointerEventButton, WindowEvent},
    };
    use std::{sync::Arc, time::Duration};

    fn fixture_post(id: &str, author: &str, body: &str) -> PostLine {
        PostLine {
            id: id.into(),
            author: author.into(),
            body: body.into(),
            time: Default::default(),
            initials: "F".into(),
            replies: 0,
            mine: false,
            pinned: false,
            edited: false,
            system: false,
            files: vec![],
            reactions: vec![],
        }
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered reader geometry"]
    fn reading_mode_fits_a_short_message_and_caps_a_long_one() {
        i_slint_backend_testing::init_no_event_loop();
        for (width, height, theme) in [(640, 500, "dark"), (1180, 790, "light")] {
            let ui = Postroom::new().unwrap();
            let appearance = ui.global::<AppearanceSettings>();
            appearance.set_theme(theme.into());
            appearance.set_message_size("large".into());
            ui.window()
                .set_size(slint::PhysicalSize::new(width, height));
            ui.show().unwrap();
            ui.set_signed_in(true);
            ui.set_selected_room("room".into());
            ui.set_reader_access(true);
            for n in [1, 200, 1] {
                ui.invoke_show_reading_mode(
                    PostRow {
                        id: "post".into(),
                        author: "Very long author name ".repeat(6).into(),
                        initials: "VL".into(),
                        time: "08:15".into(),
                        body: "Два варианта знака. ".repeat(n).into(),
                        ..Default::default()
                    },
                    "channel".into(),
                );
                mock_elapsed_time(Duration::from_millis(64));
                let size = |label| {
                    ElementHandle::find_by_accessible_label(&ui, label)
                        .next()
                        .unwrap()
                        .size()
                };
                let pane = size("Reading mode");
                let close = size("Close reading mode");
                assert!(pane.width <= width as f32 - 24. && pane.width <= 680.);
                assert!((44.0..=140.).contains(&close.width), "{close:?}");
                assert!(close.height >= 32.);
                if n == 1 {
                    assert!((120.0..=176.).contains(&pane.height), "{pane:?}");
                } else {
                    assert_eq!(pane.height, height as f32 - 24.);
                }
                ui.invoke_invalidate_reading_mode();
                mock_elapsed_time(Duration::from_millis(64));
            }
        }
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered reader controls"]
    fn reading_mode_pages_and_selects_full_text_and_fences_stale_messages() {
        assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
        i_slint_backend_testing::init_no_event_loop();
        for (width, reply) in [(1180, false), (640, true)] {
            let ui = Postroom::new().unwrap();
            let appearance = ui.global::<AppearanceSettings>();
            appearance.set_theme(if reply { "dark" } else { "light" }.into());
            appearance.set_message_size("large".into());
            crate::rich_body::wire(&ui);
            ui.set_teams(ModelRc::new(VecModel::<TeamRow>::default()));
            ui.set_rooms(ModelRc::new(VecModel::<RoomRow>::default()));
            ui.on_filter_rooms(crate::filter_rooms);
            ui.set_posts(ModelRc::new(VecModel::<PostRow>::default()));
            ui.set_replies(ModelRc::new(VecModel::<PostRow>::default()));
            ui.window().set_size(slint::PhysicalSize::new(width, 720));
            ui.show().unwrap();
            ui.window()
                .dispatch_event(WindowEvent::WindowActiveChanged(true));
            let state = Ui::default();
            let navigation = Navigation::default();
            let visibility = Visibility::default();
            let (commands, _received) = tokio::sync::mpsc::unbounded_channel();
            crate::wire_callbacks(&ui, &state, &commands, &navigation, &visibility);

            let text = format!(
                "{}Конец сообщения 🧭",
                "Длинное сообщение с русским текстом. ".repeat(150)
            );
            let source = fixture_post("source", "Reader author", &text);
            let tail = fixture_post("tail", "Tail author", "The most recent message");
            let mut view = Snapshot {
                signed_in: true,
                post_access_online: true,
                epoch: 1,
                membership_revision: 1,
                team: "Team".into(),
                channel: "Room".into(),
                teams: vec![("team".into(), "Team".into())],
                rooms: vec![RoomLine {
                    id: "room".into(),
                    name: "Room".into(),
                    detail: String::new(),
                    unread: 0,
                    mentions: 0,
                    last_post_at: 0,
                    direct: false,
                }],
                ..Snapshot::default()
            };
            view.selection.team = "team".into();
            view.selection.room(Some("room".into()));
            if reply {
                view.selection.thread(Some("parent".into()));
                view.thread_parent = Some(fixture_post("parent", "Parent author", "Thread root"));
                view.posts = vec![fixture_post("channel", "Channel author", "Channel body")];
                view.replies = vec![source, tail];
            } else {
                view.posts = vec![source, tail];
            }

            let settle = || {
                for _ in 0..8 {
                    mock_elapsed_time(Duration::from_millis(35));
                }
            };
            let render = |view: Snapshot| {
                crate::render(&ui, &state, &navigation, &visibility, Arc::new(view));
                settle();
            };
            let item = |label: &str| ElementHandle::find_by_accessible_label(&ui, label).next();
            let click = |label| {
                item(label)
                    .unwrap_or_else(|| panic!("Missing {label}"))
                    .mock_single_click(PointerEventButton::Left);
                settle();
            };
            let down =
                |text: SharedString| ui.window().dispatch_event(WindowEvent::KeyPressed { text });
            let up = |text: SharedString| {
                ui.window()
                    .dispatch_event(WindowEvent::KeyReleased { text })
            };
            let press = |text: SharedString| {
                down(text.clone());
                up(text);
                settle();
            };
            let scroll_to_source = || {
                if let Some(tail) = item("More message actions by Tail author") {
                    tail.scroll(0., 20_000.);
                    settle();
                }
            };
            let offset = || {
                if reply {
                    ui.get_thread_reading_offset()
                } else {
                    ui.get_channel_reading_offset()
                }
            };
            let address = if reply { "thread:parent" } else { "room" };
            render(view.clone());
            scroll_to_source();
            let before = offset();
            ui.invoke_remember_reading_anchor(
                address.into(),
                ReadingAnchor {
                    post_id: "source".into(),
                    relative_y: 0.,
                    row: 0,
                },
            );
            let anchor = ui.invoke_recall_reading_anchor(address.into());

            let now = tokio::time::Instant::now();
            *visibility.lock().unwrap() = Some(crate::controller::VisibleRoom {
                epoch: view.epoch,
                intent: view.intent,
                selection: view.selection.clone(),
                latest_post: "tail".into(),
                since: now,
                sampled: now,
            });
            click("More message actions by Reader author");
            click("Read full message");
            assert!(ui.get_reading_open());
            assert!(visibility.lock().unwrap().is_none());
            assert!(!ui.get_channel_readable() && !ui.get_notification_thread_readable());
            let origin = item("Full message text").unwrap().absolute_position().y;
            press(Key::PageDown.into());
            assert!(item("Full message text").unwrap().absolute_position().y < origin - 10.);
            press(Key::PageUp.into());
            assert!(
                (item("Full message text").unwrap().absolute_position().y - origin).abs() <= 2.
            );

            down(Key::Control.into());
            press("a".into());
            press("c".into());
            up(Key::Control.into());
            let copied = with_existing_context(|context| {
                context
                    .platform()
                    .clipboard_text(Clipboard::DefaultClipboard)
            })
            .unwrap();
            assert_eq!(copied.as_deref(), Some(text.as_str()));

            if reply {
                press(Key::Escape.into());
            } else {
                press(Key::Tab.into());
                press(Key::Return.into());
            }
            assert!(!ui.get_reading_open());
            assert!(ui.get_reading_post().body.is_empty());
            assert!((offset() - before).abs() <= 1.);
            assert_eq!(ui.invoke_recall_reading_anchor(address.into()), anchor);
            // Return is handled by the original More button after Escape.
            press(Key::Return.into());
            item("Read full message")
                .unwrap()
                .invoke_accessible_default_action();
            settle();
            assert!(ui.get_reading_open());
            if reply {
                navigation.store(1, Ordering::Release);
                view.membership_revision += 1;
                Arc::make_mut(&mut view.denied_rooms).insert("room".into(), "team".into());
                view.rooms.clear();
                render(view);
            } else {
                view.posts[0].body.push_str(" Новая редакция.");
                view.posts[0].edited = true;
                render(view);
                assert!(!ui.get_reading_open());
                scroll_to_source();
                click("More message actions by Reader author");
                press(Key::Tab.into());
                press(Key::Tab.into());
                press(Key::Return.into());
                assert!(ui.get_reading_open());
                ui.invoke_select_room("another-room".into());
                assert_eq!(navigation.load(Ordering::Acquire), 1);
            }
            assert!(!ui.get_reading_open());
            assert!(ui.get_reading_post().body.is_empty());
            assert!(item("Full message text").is_none());
        }
    }
}
