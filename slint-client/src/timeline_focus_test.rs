use crate::{
    Navigation, NavigationHistory, PostLine, PostRow, Postroom, Snapshot, Ui, Visibility,
    controller::Command, navigation_history::Address, workspace::Selection,
};
use i_slint_backend_testing::{ElementHandle, mock_elapsed_time};
use i_slint_core::{accessibility::AccessibleStringProperty, window::WindowInner};
use slint::{
    ComponentHandle, ModelRc, PhysicalSize, VecModel,
    platform::{Key, PointerEventButton, WindowEvent},
};
use std::{cell::Cell, rc::Rc, sync::Arc, time::Duration};
use tokio::sync::mpsc;

struct Fixture {
    ui: Postroom,
    state: Ui,
    navigation: Navigation,
    visibility: Visibility,
    commands: mpsc::UnboundedReceiver<Command>,
}

impl Fixture {
    fn new(width: u32) -> Self {
        assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.set_posts(ModelRc::new(VecModel::<PostRow>::default()));
        ui.set_replies(ModelRc::new(VecModel::<PostRow>::default()));
        ui.window().set_size(PhysicalSize::new(width, 700));
        let state = Ui::default();
        let navigation = Navigation::default();
        let visibility = Visibility::default();
        let (sender, commands) = mpsc::unbounded_channel();
        crate::wire_callbacks(&ui, &state, &sender, &navigation, &visibility);
        crate::navigation_history::wire(&ui, &state, &sender, &navigation);
        ui.show().unwrap();
        ui.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        Self {
            ui,
            state,
            navigation,
            visibility,
            commands,
        }
    }

    fn show(&self, view: &Snapshot) {
        self.render(view);
        Self::settle();
    }

    fn render(&self, view: &Snapshot) {
        crate::render(
            &self.ui,
            &self.state,
            &self.navigation,
            &self.visibility,
            Arc::new(view.clone()),
        );
    }

    fn settle() {
        for _ in 0..8 {
            mock_elapsed_time(Duration::from_millis(35));
        }
    }

    fn press(&self, key: Key) {
        self.dispatch_key(key);
        Self::settle();
    }

    fn dispatch_key(&self, key: Key) {
        self.ui
            .window()
            .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
        self.ui
            .window()
            .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
    }

    fn label(&self, label: &str) -> Option<ElementHandle> {
        ElementHandle::find_by_accessible_label(&self.ui, label).next()
    }

    fn open_workspace_accounts(&self) {
        self.label("Workspace menu")
            .unwrap()
            .invoke_accessible_default_action();
        for _ in 0..8 {
            if self.focus_label().as_deref() == Some("Drafts") {
                break;
            }
            mock_elapsed_time(Duration::from_millis(1));
        }
        assert_eq!(self.focus_label().as_deref(), Some("Drafts"));

        // Dispatch keys without the usual 35 ms frame so Accounts opens first.
        for _ in 0..16 {
            if self.focus_label().as_deref() == Some("Accounts…") {
                break;
            }
            self.dispatch_key(Key::DownArrow);
        }
        assert_eq!(self.focus_label().as_deref(), Some("Accounts…"));
        self.dispatch_key(Key::Return);
        for _ in 0..8 {
            if self.ui.get_accounts_open()
                && self.focus_label().as_deref() == Some("Close accounts")
            {
                break;
            }
            mock_elapsed_time(Duration::from_millis(1));
        }
        assert!(self.ui.get_accounts_open());
        assert_eq!(self.focus_label().as_deref(), Some("Close accounts"));
    }

    fn focus_label(&self) -> Option<slint::SharedString> {
        WindowInner::from_pub(self.ui.window())
            .focus_item
            .borrow()
            .upgrade()
            .and_then(|item| item.accessible_string_property(AccessibleStringProperty::Label))
    }
}

fn post(index: u32) -> PostLine {
    PostLine {
        id: format!("post-{index}"),
        author: format!("Post {index}"),
        body: "Synthetic timeline message".into(),
        time: Default::default(),
        initials: "P".into(),
        replies: 0,
        mine: false,
        pinned: false,
        edited: false,
        system: false,
        files: Vec::new(),
        reactions: Vec::new(),
    }
}

fn channel(posts: Vec<PostLine>) -> Snapshot {
    Snapshot {
        epoch: 1,
        signed_in: true,
        server: "http://127.0.0.1:32123".into(),
        selection: Selection {
            team: "team".into(),
            room: Some("room".into()),
            ..Selection::default()
        },
        posts,
        ..Snapshot::default()
    }
}

fn loading(intent: u64) -> Snapshot {
    Snapshot {
        epoch: 1,
        intent,
        signed_in: true,
        busy: true,
        ..Snapshot::default()
    }
}

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered timeline controls"]
fn escape_restores_the_unmounted_thread_opener_after_history_prepend() {
    let mut fixture = Fixture::new(1180);
    let mut view = channel((40..80).map(post).collect());
    fixture.show(&view);
    let opener = "Open thread by Post 79";
    fixture
        .label(opener)
        .expect("the latest row is initially visible")
        .mock_single_click(PointerEventButton::Left);
    assert!(matches!(
        fixture.commands.try_recv(),
        Ok(Command::OpenThread(1, 1, room, id)) if room == "room" && id == "post-79"
    ));
    view.intent = 1;
    view.selection.thread(Some("post-79".into()));
    fixture.show(&view);
    assert_eq!(fixture.ui.get_thread_root(), "post-79");

    view.posts.splice(..0, (0..40).map(post));
    fixture.show(&view);
    fixture
        .label(opener)
        .expect("the timeline is still following the latest row")
        .scroll(0., 20_000.);
    Fixture::settle();
    assert!(
        fixture.label(opener).is_none(),
        "the original opener must be unmounted"
    );

    fixture
        .label("Reply message")
        .expect("reply editor")
        .mock_single_click(PointerEventButton::Left);
    fixture.press(Key::Escape);
    assert!(matches!(
        fixture.commands.try_recv(),
        Ok(Command::CloseThread(1, 2, id)) if id == "post-79"
    ));
    view.intent = 2;
    view.selection.thread(None);
    fixture.show(&view);
    assert!(fixture.ui.get_thread_root().is_empty());
    assert_eq!(fixture.focus_label().as_deref(), Some(opener));

    fixture.press(Key::Return);
    assert!(matches!(
        fixture.commands.try_recv(),
        Ok(Command::OpenThread(1, 3, room, id)) if room == "room" && id == "post-79"
    ));
}

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered timeline controls"]
fn escape_restores_compact_thread_opener_after_managed_loading_frames() {
    let mut fixture = Fixture::new(900);
    let mut view = channel(vec![post(1), post(2)]);
    fixture.show(&view);
    let opener = "Open thread by Post 1";
    fixture
        .label(opener)
        .unwrap()
        .mock_single_click(PointerEventButton::Left);
    assert!(matches!(
        fixture.commands.try_recv(),
        Ok(Command::OpenThread(1, 1, room, id)) if room == "room" && id == "post-1"
    ));

    fixture.show(&loading(1));
    assert!(fixture.ui.get_selected_room().is_empty());
    assert!(!fixture.ui.get_drop_channel_visible());
    view.intent = 1;
    view.selection.thread(Some("post-1".into()));
    view.thread_parent = Some(view.posts[0].clone());
    view.reply_draft.text = "Synthetic unsent reply".into();
    view.reply_draft.edit = 1;
    fixture.show(&view);
    assert!(!fixture.ui.get_drop_channel_visible());
    assert!(fixture.ui.get_drop_reply_visible());
    fixture
        .label("Reply message")
        .unwrap()
        .mock_single_click(PointerEventButton::Left);
    assert_eq!(fixture.focus_label().as_deref(), Some("Reply message"));

    // The peer's reply updates both the parent row and the thread model.
    view.posts[0].replies = 1;
    view.thread_parent = Some(view.posts[0].clone());
    view.replies.push(post(3));
    fixture.show(&view);
    assert_eq!(fixture.focus_label().as_deref(), Some("Reply message"));
    assert_eq!(fixture.ui.get_reply_draft(), "Synthetic unsent reply");

    fixture.press(Key::Escape);
    assert!(matches!(
        fixture.commands.try_recv(),
        Ok(Command::CloseThread(1, 2, id)) if id == "post-1"
    ));
    fixture.show(&loading(2));
    assert!(!fixture.ui.get_drop_channel_visible());
    view.intent = 2;
    view.selection.thread(None);
    view.thread_parent = None;
    view.replies.clear();
    view.reply_draft = Default::default();
    fixture.show(&view);
    assert!(fixture.ui.get_thread_root().is_empty());
    assert!(fixture.ui.get_drop_channel_visible());
    assert_eq!(fixture.focus_label().as_deref(), Some(opener));

    fixture.press(Key::Return);
    assert!(matches!(
        fixture.commands.try_recv(),
        Ok(Command::OpenThread(1, 3, room, id)) if room == "room" && id == "post-1"
    ));
    assert!(matches!(
        fixture.commands.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

fn open_first_thread(fixture: &mut Fixture) -> Snapshot {
    let mut view = channel(vec![post(1), post(2)]);
    view.history_address = Some(Address {
        team: "team".into(),
        room: "room".into(),
        thread: None,
        context: None,
    });
    fixture.show(&view);
    fixture
        .label("Open thread by Post 1")
        .unwrap()
        .mock_single_click(PointerEventButton::Left);
    assert!(matches!(
        fixture.commands.try_recv(),
        Ok(Command::OpenThread(1, 1, room, id)) if room == "room" && id == "post-1"
    ));
    view.intent = 1;
    view.selection.thread(Some("post-1".into()));
    view.history_address.as_mut().unwrap().thread = view.selection.root.clone();
    fixture.show(&view);
    fixture
        .label("Reply message")
        .unwrap()
        .mock_single_click(PointerEventButton::Left);
    assert_eq!(fixture.focus_label().as_deref(), Some("Reply message"));
    view
}

fn closed_channel(mut view: Snapshot) -> Snapshot {
    view.intent = 2;
    view.selection.thread(None);
    view.history_address.as_mut().unwrap().thread = None;
    view
}

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered timeline controls"]
fn two_escapes_before_close_snapshot_preserve_exact_thread_opener() {
    let mut fixture = Fixture::new(900);
    let view = open_first_thread(&mut fixture);

    fixture.press(Key::Escape);
    assert!(matches!(
        fixture.commands.try_recv(),
        Ok(Command::CloseThread(1, 2, id)) if id == "post-1"
    ));
    // The controller reply is still held, and the same editor gets another Escape.
    assert_eq!(fixture.focus_label().as_deref(), Some("Reply message"));
    fixture.press(Key::Escape);
    assert!(matches!(
        fixture.commands.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));

    fixture.show(&loading(2));
    fixture.show(&closed_channel(view));
    assert_eq!(
        fixture.focus_label().as_deref(),
        Some("Open thread by Post 1")
    );
    fixture.press(Key::Return);
    assert!(matches!(
        fixture.commands.try_recv(),
        Ok(Command::OpenThread(1, 3, room, id)) if room == "room" && id == "post-1"
    ));
}

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered timeline controls"]
fn history_back_before_thread_opener_timer_cancels_stale_focus() {
    let mut fixture = Fixture::new(900);
    let view = open_first_thread(&mut fixture);
    fixture.press(Key::Escape);
    assert!(matches!(
        fixture.commands.try_recv(),
        Ok(Command::CloseThread(1, 2, id)) if id == "post-1"
    ));

    fixture.render(&closed_channel(view));
    mock_elapsed_time(Duration::from_millis(1));
    let history = fixture.ui.global::<NavigationHistory>();
    assert!(history.get_can_back());
    assert_ne!(
        fixture.focus_label().as_deref(),
        Some("Open thread by Post 1")
    );
    assert!(history.invoke_step(false));
    assert!(matches!(
        fixture.commands.try_recv(),
        Ok(Command::VisitHistory(1, 3, address, _)) if address.thread.as_deref() == Some("post-1")
    ));

    // The Back reply is still held while the original 30 ms timer becomes due.
    Fixture::settle();
    assert!(fixture.ui.get_thread_root().is_empty());
    assert_ne!(
        fixture.focus_label().as_deref(),
        Some("Open thread by Post 1")
    );
    assert!(matches!(
        fixture.commands.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered timeline controls"]
fn opening_a_second_thread_before_opener_timer_keeps_reply_input() {
    let mut fixture = Fixture::new(1180);
    let view = open_first_thread(&mut fixture);
    fixture.press(Key::Escape);
    assert!(matches!(
        fixture.commands.try_recv(),
        Ok(Command::CloseThread(1, 2, id)) if id == "post-1"
    ));

    let mut closed = closed_channel(view);
    fixture.render(&closed);
    mock_elapsed_time(Duration::from_millis(1));
    assert!(fixture.ui.get_thread_root().is_empty());
    let old_opener = Some("Open thread by Post 1");
    assert_ne!(fixture.focus_label().as_deref(), old_opener);

    // Click the real T2 button without mock_single_click's 50 ms delay.
    let opener = fixture.label("Open thread by Post 2").unwrap();
    let origin = opener.absolute_position();
    let size = opener.size();
    let position =
        slint::LogicalPosition::new(origin.x + size.width / 2.0, origin.y + size.height / 2.0);
    let button = PointerEventButton::Left;
    for event in [
        WindowEvent::PointerMoved { position },
        WindowEvent::PointerPressed { position, button },
        WindowEvent::PointerReleased { position, button },
    ] {
        fixture.ui.window().dispatch_event(event);
    }
    assert!(matches!(
        fixture.commands.try_recv(),
        Ok(Command::OpenThread(1, 3, room, id)) if room == "room" && id == "post-2"
    ));

    // Hold T2's frame until the original timer is due. A nonempty thread root
    // must not be what prevents the focus return to T1.
    mock_elapsed_time(Duration::from_millis(35));
    assert!(fixture.ui.get_thread_root().is_empty());
    assert_ne!(fixture.focus_label().as_deref(), old_opener);
    assert!(matches!(
        fixture.commands.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));

    closed.intent = 3;
    closed.selection.thread(Some("post-2".into()));
    closed.history_address.as_mut().unwrap().thread = closed.selection.root.clone();
    let destination = closed.selection.destination(true).unwrap();
    fixture.show(&closed);
    assert_eq!(fixture.ui.get_thread_root(), "post-2");
    fixture
        .label("Reply message")
        .unwrap()
        .mock_single_click(PointerEventButton::Left);
    assert_eq!(fixture.focus_label().as_deref(), Some("Reply message"));
    let text = "Reply for the second thread";
    fixture
        .ui
        .window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.into() });
    fixture
        .ui
        .window()
        .dispatch_event(WindowEvent::KeyReleased { text: text.into() });
    assert_eq!(fixture.ui.get_reply_draft(), text);
    assert!(fixture.ui.get_draft().is_empty());
    assert!(matches!(
        fixture.commands.try_recv(),
        Ok(Command::Edit(1, key, draft)) if key == destination && draft.text == text
    ));
    assert!(matches!(
        fixture.commands.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered timeline controls"]
fn escape_closes_visible_thread_while_another_thread_open_is_pending() {
    let mut fixture = Fixture::new(1180);
    let view = open_first_thread(&mut fixture);

    fixture
        .label("Open thread by Post 2")
        .unwrap()
        .mock_single_click(PointerEventButton::Left);
    assert!(matches!(
        fixture.commands.try_recv(),
        Ok(Command::OpenThread(1, 2, room, id)) if room == "room" && id == "post-2"
    ));
    assert_eq!(fixture.ui.get_thread_root(), "post-1");
    fixture
        .label("Reply message")
        .unwrap()
        .mock_single_click(PointerEventButton::Left);
    assert_eq!(fixture.focus_label().as_deref(), Some("Reply message"));

    fixture.press(Key::Escape);
    assert!(matches!(
        fixture.commands.try_recv(),
        Ok(Command::CloseThread(1, 3, id)) if id == "post-1"
    ));
    fixture.press(Key::Escape);
    assert!(matches!(
        fixture.commands.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));

    let mut stale_open = view.clone();
    stale_open.intent = 2;
    stale_open.selection.thread(Some("post-2".into()));
    stale_open.history_address.as_mut().unwrap().thread = stale_open.selection.root.clone();
    fixture.show(&stale_open);
    assert_eq!(fixture.ui.get_thread_root(), "post-1");

    let mut closed = closed_channel(view);
    closed.intent = 3;
    fixture.show(&closed);
    assert!(fixture.ui.get_thread_root().is_empty());
    assert_ne!(
        fixture.focus_label().as_deref(),
        Some("Open thread by Post 2")
    );
}

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered timeline controls"]
fn opening_accounts_cancels_the_pending_thread_opener_focus() {
    let mut fixture = Fixture::new(900);
    let view = open_first_thread(&mut fixture);
    fixture.press(Key::Escape);
    assert!(matches!(
        fixture.commands.try_recv(),
        Ok(Command::CloseThread(1, 2, id)) if id == "post-1"
    ));

    // The closed thread is still in the current visit. Count attempts to
    // restore its opener even if a popup on this backend prevents focus theft.
    let restore_attempts = Rc::new(Cell::new(0));
    fixture.ui.on_thread_opener_focus_current({
        let restore_attempts = restore_attempts.clone();
        move || {
            restore_attempts.set(restore_attempts.get() + 1);
            true
        }
    });
    fixture.render(&closed_channel(view));
    assert!(fixture.ui.get_thread_root().is_empty());
    let attempts_before_open = restore_attempts.get();
    fixture.open_workspace_accounts();
    assert_eq!(restore_attempts.get(), attempts_before_open);

    mock_elapsed_time(Duration::from_millis(35));
    assert!(fixture.ui.get_accounts_open());
    assert_eq!(fixture.focus_label().as_deref(), Some("Close accounts"));
    assert_eq!(
        restore_attempts.get(),
        attempts_before_open,
        "the cancelled timer ran"
    );

    fixture.press(Key::Escape);
    assert!(!fixture.ui.get_accounts_open());
    assert_eq!(fixture.focus_label().as_deref(), Some("Workspace menu"));
    assert!(matches!(
        fixture.commands.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered timeline controls"]
fn accounts_open_before_thread_close_frame_keeps_focus() {
    let mut fixture = Fixture::new(900);
    let view = open_first_thread(&mut fixture);
    fixture.press(Key::Escape);
    assert!(matches!(
        fixture.commands.try_recv(),
        Ok(Command::CloseThread(1, 2, id)) if id == "post-1"
    ));

    let restore_attempts = Rc::new(Cell::new(0));
    fixture.ui.on_thread_opener_focus_current({
        let restore_attempts = restore_attempts.clone();
        move || {
            restore_attempts.set(restore_attempts.get() + 1);
            true
        }
    });
    fixture.open_workspace_accounts();
    assert_eq!(fixture.ui.get_thread_root(), "post-1");

    fixture.show(&closed_channel(view));
    assert!(fixture.ui.get_thread_root().is_empty());
    assert!(fixture.ui.get_accounts_open());
    assert_eq!(fixture.focus_label().as_deref(), Some("Close accounts"));
    assert_eq!(restore_attempts.get(), 0, "the close frame queued a return");

    fixture.press(Key::Escape);
    assert!(!fixture.ui.get_accounts_open());
    assert_eq!(fixture.focus_label().as_deref(), Some("Workspace menu"));
    assert!(matches!(
        fixture.commands.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered timeline controls"]
fn choosing_channel_editor_before_thread_opener_timer_keeps_input() {
    let mut fixture = Fixture::new(900);
    let view = open_first_thread(&mut fixture);
    let destination = view.selection.destination(false).unwrap();
    fixture.press(Key::Escape);
    assert!(matches!(
        fixture.commands.try_recv(),
        Ok(Command::CloseThread(1, 2, id)) if id == "post-1"
    ));

    fixture.render(&closed_channel(view));
    mock_elapsed_time(Duration::from_millis(1));
    assert!(fixture.ui.get_thread_root().is_empty());
    let editor = fixture.label("Message").expect("visible channel editor");
    let origin = editor.absolute_position();
    let size = editor.size();
    let position =
        slint::LogicalPosition::new(origin.x + size.width / 2.0, origin.y + size.height / 2.0);
    let button = PointerEventButton::Left;
    // The usual mock_single_click advances time by 50 ms between events.
    fixture
        .ui
        .window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    fixture
        .ui
        .window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    fixture
        .ui
        .window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
    assert_eq!(fixture.focus_label().as_deref(), Some("Message"));

    mock_elapsed_time(Duration::from_millis(35));
    assert_eq!(fixture.focus_label().as_deref(), Some("Message"));
    let text = "Draft after closing the thread";
    fixture
        .ui
        .window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.into() });
    fixture
        .ui
        .window()
        .dispatch_event(WindowEvent::KeyReleased { text: text.into() });
    assert_eq!(fixture.ui.get_draft(), text);
    assert!(matches!(
        fixture.commands.try_recv(),
        Ok(Command::Edit(1, key, draft)) if key == destination && draft.text == text
    ));
    assert!(matches!(
        fixture.commands.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}
