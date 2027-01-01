use crate::{
    Navigation, PostLine, PostRow, Postroom, Snapshot, Ui, Visibility, controller::Command,
    workspace::Selection,
};
use i_slint_backend_testing::{ElementHandle, mock_elapsed_time};
use i_slint_core::{accessibility::AccessibleStringProperty, window::WindowInner};
use slint::{
    ComponentHandle, ModelRc, PhysicalSize, VecModel,
    platform::{Key, PointerEventButton, WindowEvent},
};
use std::{sync::Arc, time::Duration};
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
        crate::render(
            &self.ui,
            &self.state,
            &self.navigation,
            &self.visibility,
            Arc::new(view.clone()),
        );
        Self::settle();
    }

    fn settle() {
        for _ in 0..8 {
            mock_elapsed_time(Duration::from_millis(35));
        }
    }

    fn press(&self, key: Key) {
        self.ui
            .window()
            .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
        self.ui
            .window()
            .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
        Self::settle();
    }

    fn label(&self, label: &str) -> Option<ElementHandle> {
        ElementHandle::find_by_accessible_label(&self.ui, label).next()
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
