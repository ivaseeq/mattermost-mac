use crate::{AppearanceSettings, PostRow, Postroom, rich_body};
use i_slint_backend_testing::{AccessibleRole, ElementHandle};
use slint::{
    ComponentHandle, ModelRc, PhysicalSize, VecModel,
    platform::{
        Platform, WindowAdapter,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    },
};
use std::rc::Rc;

struct Screen(Rc<MinimalSoftwareWindow>);

impl Platform for Screen {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

// The mock font in the testing backend doesn't reproduce wrapped Cyrillic
// labels. Use the compiled UI and a software-rendered window at its minimum size.
#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for the visible composer buttons"]
fn both_send_buttons_fit_the_minimum_window_after_language_changes() {
    let screen = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Screen(screen.clone()))).unwrap();
    let size = PhysicalSize::new(640, 500);
    screen.set_size(size);
    let ui = Postroom::new().unwrap();
    screen.set_size(size);
    ui.show().unwrap();
    ui.set_signed_in(true);
    ui.set_selected_team("team".into());
    ui.set_selected_room("room".into());
    ui.set_draft("channel draft".into());
    ui.set_reply_draft("thread draft".into());
    let parent = PostRow {
        id: "root".into(),
        author: "Nora".into(),
        body: "Test **message**".into(),
        formatted: rich_body::format("Test **message**"),
        ..Default::default()
    };
    ui.set_posts(ModelRc::new(VecModel::from(vec![parent.clone()])));
    let settings = ui.global::<AppearanceSettings>();
    settings.set_ready(true);
    super::bind_choices(&ui, |_| {});
    for (language, send, reply) in [
        ("russian", "Отправить", "Ответить"),
        ("english", "Send", "Send reply"),
    ] {
        settings.invoke_select("language".into(), language.into());
        for (id, label) in [("", send), ("root", reply), ("", send)] {
            ui.set_thread_root(id.into());
            // A hidden channel can have a long delivery warning when a
            // thread fills the window. It must not stretch the active pane.
            ui.set_channel_delivery(crate::DeliveryState {
                attempt: if id.is_empty() {
                    "".into()
                } else {
                    "pending".into()
                },
                busy: false,
            });
            ui.set_thread_parent(if id.is_empty() {
                PostRow::default()
            } else {
                parent.clone()
            });
            for _ in 0..3 {
                slint::platform::update_timers_and_animations();
                let image = ui.window().take_snapshot().unwrap();
                assert_eq!((image.width(), image.height()), (size.width, size.height));
            }
            let button = ElementHandle::find_by_accessible_label(&ui, label)
                .find(|item| item.accessible_role() == Some(AccessibleRole::Button))
                .unwrap_or_else(|| panic!("missing {label}"));
            let p = button.absolute_position();
            let extent = button.size();
            assert!(
                extent.width > 0.
                    && extent.height > 0.
                    && p.x >= 0.
                    && p.y >= 0.
                    && p.x + extent.width <= size.width as f32
                    && p.y + extent.height <= size.height as f32,
                "{label} is outside {size:?} at {p:?} with size {extent:?}"
            );
        }
        assert_eq!(ui.get_draft(), "channel draft");
        assert_eq!(ui.get_reply_draft(), "thread draft");
    }
    ui.hide().unwrap();
}
