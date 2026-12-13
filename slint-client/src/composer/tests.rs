use super::*;

#[test]
fn emoji_search_prioritizes_an_exact_shortcode_and_limits_results() {
    assert_eq!(standard_emoji("rocket")[0].value, "🚀");
    assert_eq!(standard_emoji("+1")[0].value, "👍");
    assert_eq!(standard_emoji("").len(), LIMIT);
    assert!(standard_emoji("does_not_exist_xyz").is_empty());
}

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered composer controls"]
fn both_editors_route_completion_formatting_and_ime_before_submit() {
    use i_slint_backend_testing::{ElementHandle, mock_elapsed_time};
    use slint::platform::PointerEventButton;
    use std::cell::Cell;

    assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
    i_slint_backend_testing::init_no_event_loop();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let ui = Postroom::new().unwrap();
    wire(
        &ui,
        runtime.handle().clone(),
        ClientSlot::default(),
        Ui::default(),
    );
    ui.window().set_size(slint::PhysicalSize::new(1180, 700));
    ui.show().unwrap();
    ui.set_signed_in(true);
    ui.set_selected_team("team".into());
    ui.set_selected_room("room".into());
    ui.set_thread_root("root".into());

    let serial = Rc::new(Cell::new(0));
    let next = serial.clone();
    let weak = ui.as_weak();
    ui.global::<ComposerTools>()
        .on_search(move |marker, _, reply| {
            let request = next.get() + 1;
            next.set(request);
            let choices = match marker.as_str() {
                "@" => ["@alexa", "@alex"],
                "~" => ["~general", "~garden"],
                _ => ["😊", "🚀"],
            };
            let choices = choices
                .into_iter()
                .map(|value| ComposerChoice {
                    label: value.into(),
                    value: value.into(),
                    ..Default::default()
                })
                .collect();
            show_results(&weak.unwrap(), reply, request, choices);
            request
        });
    let sends = Rc::new(RefCell::new(Vec::new()));
    let edits = Rc::new(RefCell::new(Vec::new()));
    for reply in [false, true] {
        let sends = sends.clone();
        let send = move |text: SharedString| sends.borrow_mut().push((reply, text));
        if reply {
            ui.on_send_reply(send);
        } else {
            ui.on_send_post(send);
        }
    }
    let recorded = edits.clone();
    ui.on_change_draft(move |text, reply| recorded.borrow_mut().push((reply, text)));
    let tick = || mock_elapsed_time(Duration::from_millis(32));
    let press = |key: &str| {
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
        tick();
    };
    let command = |key: &str| {
        ui.window().dispatch_event(WindowEvent::KeyPressed {
            text: "\u{11}".into(),
        });
        press(key);
        ui.window().dispatch_event(WindowEvent::KeyReleased {
            text: "\u{11}".into(),
        });
    };
    let click = |label| {
        ElementHandle::find_by_accessible_label(&ui, label)
            .next()
            .unwrap_or_else(|| panic!("Missing {label}"))
            .mock_single_click(PointerEventButton::Left);
        tick();
    };

    tick();
    click("Message");
    press("@al");
    press("\u{f701}");
    press("\n");
    assert_eq!(ui.get_draft(), "@alex ");
    assert_eq!(edits.borrow().last().unwrap(), &(false, "@alex ".into()));
    assert!(sends.borrow().is_empty());

    click("Reply message");
    press("~ga");
    click("~garden");
    assert_eq!(ui.get_reply_draft(), "~garden ");
    press(":smi");
    press("\t");
    assert_eq!(ui.get_reply_draft(), "~garden 😊 ");
    command("a");
    let reply_x = ElementHandle::find_by_accessible_label(&ui, "Reply message")
        .next()
        .unwrap()
        .absolute_position()
        .x;
    ElementHandle::find_by_accessible_label(&ui, "Show Markdown formatting")
        .find(|button| button.absolute_position().x > reply_x)
        .unwrap()
        .mock_single_click(PointerEventButton::Left);
    tick();
    click("Bold");
    assert_eq!(ui.get_reply_draft(), "**~garden 😊** ");
    assert_eq!(
        edits.borrow().last().unwrap(),
        &(true, "**~garden 😊** ".into())
    );

    command("a");
    press("\u{f703}"); // Collapse the selection at the end of the message.
    let event = InternalKeyEvent {
        event_type: KeyEventType::UpdateComposition,
        preedit_text: "にほ".into(),
        ..Default::default()
    };
    ui.window().dispatch_event(WindowEvent::internal(event));
    tick();
    press("\n");
    command("\n");
    press("\u{1b}");
    assert!(sends.borrow().is_empty());
    assert_eq!(ui.get_thread_root(), "root");
    assert_eq!(ui.get_reply_draft(), "**~garden 😊** ");
    insert(&ui, "日本".into(), KeyEventType::CommitComposition);
    tick();
    assert_eq!(ui.get_reply_draft(), "**~garden 😊** 日本");
    command("\n");
    assert_eq!(sends.borrow().as_slice(), [(true, ui.get_reply_draft())]);
    assert_eq!(ui.get_draft(), "@alex ");

    click("Message");
    command("a");
    press("@al");
    let old_request = serial.get();
    ui.set_thread_root("".into());
    ui.set_selected_room("other".into());
    tick();
    show_results(
        &ui,
        false,
        old_request,
        vec![ComposerChoice {
            label: "@stale".into(),
            value: "@stale".into(),
            ..Default::default()
        }],
    );
    tick();
    press("\n");
    assert_eq!(ui.get_draft(), "@al\n");
    assert_eq!(sends.borrow().len(), 1);
}

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered composer controls"]
fn return_mode_in_both_editors_respects_modifiers_repeat_and_candidate_confirmation() {
    use i_slint_backend_testing::{ElementHandle, mock_elapsed_time};
    use slint::platform::PointerEventButton;

    assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
    i_slint_backend_testing::init_no_event_loop();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let ui = Postroom::new().unwrap();
    wire(
        &ui,
        runtime.handle().clone(),
        ClientSlot::default(),
        Ui::default(),
    );
    ui.window().set_size(slint::PhysicalSize::new(1180, 700));
    ui.show().unwrap();
    ui.set_signed_in(true);
    ui.set_selected_team("team".into());
    ui.set_selected_room("room".into());

    let tools = ui.global::<ComposerTools>();
    // This test drives the UI contract with an isolated, in-memory account.
    tools.set_return_mode_ready(true);
    let weak = ui.as_weak();
    tools.on_choose_return_mode(move |mode| {
        weak.unwrap()
            .global::<ComposerTools>()
            .set_send_on_return(mode)
    });
    tools.on_search(|_, _, _| 17);

    let sent = Rc::new(RefCell::new(Vec::new()));
    let observed = sent.clone();
    ui.on_send_post(move |text| observed.borrow_mut().push((false, text)));
    let observed = sent.clone();
    ui.on_send_reply(move |text| observed.borrow_mut().push((true, text)));

    let tick = || {
        mock_elapsed_time(Duration::from_millis(32));
        mock_elapsed_time(Duration::from_millis(32));
    };
    let key_down = |key: &str| {
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: key.into() })
    };
    let key_up = |key: &str| {
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: key.into() })
    };
    let press = |key: &str| {
        key_down(key);
        key_up(key);
        tick();
    };
    let modified = |modifier: &str, key: &str| {
        key_down(modifier);
        press(key);
        key_up(modifier);
    };
    let click = |label| {
        ElementHandle::find_by_accessible_label(&ui, label)
            .next()
            .unwrap_or_else(|| panic!("Missing {label}"))
            .mock_single_click(PointerEventButton::Left);
        tick();
    };

    tick();
    click("Message");
    press("channel");
    press("\n");
    assert_eq!(ui.get_draft(), "channel\n");
    assert!(sent.borrow().is_empty());
    modified("\u{11}", "\n");
    assert_eq!(sent.borrow().as_slice(), [(false, "channel\n".into())]);

    click("Message Return behavior, Return inserts a new line");
    click("Return sends. Shift+Return inserts a new line");
    assert!(tools.get_send_on_return());
    key_down("\n");
    ui.window()
        .dispatch_event(WindowEvent::KeyPressRepeated { text: "\n".into() });
    key_up("\n");
    tick();
    assert_eq!(sent.borrow().len(), 2);

    ui.set_thread_root("root".into());
    ui.window().set_size(slint::PhysicalSize::new(680, 640));
    tick();
    click("Reply message");
    press("reply");
    press("\n");
    assert_eq!(sent.borrow().last().unwrap(), &(true, "reply".into()));
    modified("\u{11}", "a");
    modified("\u{10}", "\n"); // Shift+Return replaces the selection with a line break.
    assert_eq!(ui.get_reply_draft(), "\n");
    assert_eq!(sent.borrow().len(), 3);

    press("@ri");
    press("\n"); // No send while the autocomplete response is outstanding.
    assert_eq!(ui.get_reply_draft(), "\n@ri");
    assert_eq!(sent.borrow().len(), 3);
    show_results(
        &ui,
        true,
        17,
        vec![ComposerChoice {
            label: "@river".into(),
            value: "@river".into(),
            ..Default::default()
        }],
    );
    tick();
    modified("\u{11}", "\n");
    assert_eq!(ui.get_reply_draft(), "\n@river ");
    assert_eq!(sent.borrow().len(), 3);

    ui.window()
        .dispatch_event(WindowEvent::internal(InternalKeyEvent {
            event_type: KeyEventType::UpdateComposition,
            preedit_text: "にほ".into(),
            ..Default::default()
        }));
    press("\n");
    modified("\u{11}", "\n");
    assert_eq!(sent.borrow().len(), 3);
    insert(&ui, "日本".into(), KeyEventType::CommitComposition);
    tick();
    press("\n");
    assert_eq!(
        sent.borrow().last().unwrap(),
        &(true, "\n@river 日本".into())
    );

    click("Reply Return behavior, Return sends");
    press("\u{f700}");
    press("\n");
    assert!(!tools.get_send_on_return());
    press("\n");
    assert_eq!(ui.get_reply_draft(), "\n@river 日本\n");
    assert_eq!(sent.borrow().len(), 4);
}
