use crate::{PostRow, Postroom};
use i_slint_backend_testing::{ElementHandle, mock_elapsed_time};
use slint::{
    ComponentHandle, ModelRc, VecModel,
    platform::{PointerEventButton, WindowEvent},
};
use std::{cell::RefCell, rc::Rc, time::Duration};

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered timeline controls"]
fn escape_restores_the_unmounted_thread_opener_after_history_prepend() {
    assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
    i_slint_backend_testing::init_no_event_loop();
    let ui = Postroom::new().unwrap();
    ui.on_find_post_row(crate::find_post_row);
    ui.window().set_size(slint::PhysicalSize::new(1180, 700));
    ui.show().unwrap();
    ui.set_signed_in(true);
    ui.set_selected_room("room".into());

    let post = |index| PostRow {
        id: format!("post-{index}").into(),
        author: format!("Post {index}").into(),
        body: "Synthetic timeline message".into(),
        ..Default::default()
    };
    let posts = Rc::new(VecModel::from((40..80).map(post).collect::<Vec<_>>()));
    ui.set_posts(ModelRc::from(posts.clone()));

    let opened = Rc::new(RefCell::new(Vec::new()));
    let observed = opened.clone();
    let weak = ui.as_weak();
    ui.on_open_thread(move |id| {
        observed.borrow_mut().push(id.clone());
        weak.unwrap().set_thread_root(id);
    });
    let weak = ui.as_weak();
    ui.on_close_thread(move || weak.unwrap().set_thread_root("".into()));

    let settle = || {
        for _ in 0..8 {
            mock_elapsed_time(Duration::from_millis(35));
        }
    };
    let press = |key: &str| {
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
        settle();
    };
    let opener = || ElementHandle::find_by_accessible_label(&ui, "Open thread by Post 79").next();
    settle();
    opener()
        .expect("the latest row is initially visible")
        .mock_single_click(PointerEventButton::Left);
    settle();
    assert_eq!(ui.get_thread_root(), "post-79");

    for index in (0..40).rev() {
        posts.insert(0, post(index));
    }
    settle();
    opener()
        .expect("the timeline is still following the latest row")
        .scroll(0., 20_000.);
    settle();
    assert!(opener().is_none(), "the original opener must be unmounted");

    ElementHandle::find_by_accessible_label(&ui, "Reply message")
        .next()
        .expect("reply editor")
        .mock_single_click(PointerEventButton::Left);
    press("\u{1b}");
    assert!(ui.get_thread_root().is_empty());
    press("\n");
    assert_eq!(opened.borrow().as_slice(), ["post-79", "post-79"]);
}
