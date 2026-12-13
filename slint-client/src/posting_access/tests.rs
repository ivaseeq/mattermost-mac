use super::*;
use crate::{ComposerTools, DeliveryState, FileRow};
use i_slint_backend_testing::{ElementHandle, mock_elapsed_time};
use slint::{
    ComponentHandle, Model, ModelRc, VecModel,
    platform::{PointerEventButton, WindowEvent},
};
use std::{cell::Cell, rc::Rc, time::Duration};

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered composer controls"]
fn read_only_composer_preserves_draft_attachment_chips_and_delivery_at_minimum_size() {
    assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
    i_slint_backend_testing::init_no_event_loop();
    let ui = Postroom::new().unwrap();
    ui.window().set_size(slint::PhysicalSize::new(640, 500));
    ui.show().unwrap();
    ui.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    ui.set_signed_in(true);
    ui.set_selected_team("team".into());
    ui.set_selected_room("room".into());
    ui.set_channel_name("Room".into());
    ui.set_draft("Keep".into());
    ui.set_draft_files(ModelRc::new(VecModel::from(vec![FileRow {
        id: "file".into(),
        name: "notes.txt".into(),
        ..FileRow::default()
    }])));
    ui.set_channel_posting_restriction("permission".into());
    ui.global::<ComposerTools>().set_send_on_return(true);

    let sends = Rc::new(Cell::new(0));
    let observed = sends.clone();
    ui.on_send_post(move |_| observed.set(observed.get() + 1));
    let rechecks = Rc::new(Cell::new(0));
    let observed = rechecks.clone();
    ui.on_refresh_posting(move || observed.set(observed.get() + 1));
    let delivery_checks = Rc::new(Cell::new(0));
    let observed = delivery_checks.clone();
    ui.on_check_delivery(move |reply, attempt| {
        assert!(!reply && attempt == "pending");
        observed.set(observed.get() + 1);
    });
    let tick = || mock_elapsed_time(Duration::from_millis(32));
    let item = |label| {
        ElementHandle::find_by_accessible_label(&ui, label)
            .next()
            .unwrap_or_else(|| panic!("missing {label}"))
    };
    let key = |value: &str, down| {
        ui.window().dispatch_event(if down {
            WindowEvent::KeyPressed { text: value.into() }
        } else {
            WindowEvent::KeyReleased { text: value.into() }
        });
    };
    let press = |value| {
        key(value, true);
        key(value, false);
        tick();
    };
    let explicit = || {
        key("\u{11}", true);
        press("\n");
        key("\u{11}", false);
    };
    tick();

    assert_eq!(item("Send").accessible_enabled(), Some(false));
    let draft_hint = "Draft only. Sending is unavailable.";
    assert!(
        item("Message")
            .accessible_description()
            .unwrap()
            .contains(draft_hint)
    );
    assert_eq!(
        item("Remove attachment notes.txt").accessible_enabled(),
        Some(true)
    );
    let recheck = item("Recheck posting access");
    assert!(recheck.absolute_position().y + recheck.size().height <= 500.0);
    recheck.mock_single_click(PointerEventButton::Left);
    tick();
    assert_eq!(rechecks.get(), 1);
    let saved = ui.get_draft();
    explicit();
    assert_eq!(ui.get_draft(), saved);
    assert_eq!(sends.get(), 0);
    press("\n");
    assert_eq!(ui.get_draft().replace('\n', ""), saved.as_str());
    assert_eq!(sends.get(), 0);
    assert_eq!(ui.get_draft_files().row_count(), 1);

    ui.set_channel_delivery(DeliveryState {
        attempt: "pending".into(),
        busy: false,
    });
    explicit();
    assert_eq!(delivery_checks.get(), 1);
    assert_eq!(sends.get(), 0);
    ui.set_channel_delivery(DeliveryState::default());
    ui.set_channel_posting_restriction("".into());
    assert!(
        !item("Message")
            .accessible_description()
            .unwrap()
            .contains(draft_hint)
    );
    explicit();
    assert_eq!(sends.get(), 1);
    ui.set_thread_root("root".into());
    ui.set_reply_draft("Reply kept".into());
    ui.set_reply_posting_restriction("thread".into());
    let replies = Rc::new(Cell::new(0));
    let observed = replies.clone();
    ui.on_send_reply(move |_| observed.set(observed.get() + 1));
    tick();
    assert_eq!(item("Send reply").accessible_enabled(), Some(false));
    assert!(
        item("Reply message")
            .accessible_description()
            .unwrap()
            .contains(draft_hint)
    );
    item("Reply message").mock_single_click(PointerEventButton::Left);
    explicit();
    assert_eq!(ui.get_reply_draft(), "Reply kept");
    assert_eq!(replies.get(), 0);
    assert_eq!(sends.get(), 1);
    ui.hide().unwrap();
}
