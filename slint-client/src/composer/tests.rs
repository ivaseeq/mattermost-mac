use super::*;

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered composer controls"]
fn recent_emoji_picker_labels_its_section_and_keyboard_selection_edits_only() {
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
    ui.window().set_size(slint::PhysicalSize::new(640, 640));
    ui.show().unwrap();
    ui.set_signed_in(true);
    ui.set_selected_team("team".into());
    ui.set_selected_room("room".into());
    ui.on_send_post(|_| panic!("Choosing a recent emoji must never send"));
    let weak = ui.as_weak();
    ui.global::<ComposerTools>()
        .on_search(move |marker, _, reply, picker| {
            assert_eq!(marker, ":");
            assert!(picker && !reply);
            let (choices, recent_count) = emoji_history::picker(&["🦀".into()]);
            show_results(&weak.unwrap(), reply, 17, choices, recent_count);
            17
        });

    let tick = || mock_elapsed_time(Duration::from_millis(32));
    tick();
    ElementHandle::find_by_accessible_label(&ui, "Choose emoji")
        .next()
        .unwrap()
        .mock_single_click(PointerEventButton::Left);
    tick();
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Recently used")
            .next()
            .is_some()
    );
    assert!(ui.get_draft().is_empty());
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: "\n".into() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text: "\n".into() });
    tick();
    assert_eq!(ui.get_draft(), "🦀");
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Recently used")
            .next()
            .is_none()
    );
}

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
        .on_search(move |marker, _, reply, _| {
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
            show_results(&weak.unwrap(), reply, request, choices, 0);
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
        0,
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
    tools.on_search(|_, _, _, _| 17);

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
        0,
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

#[test]
fn revoking_another_room_clears_both_completion_models_and_pending_requests() {
    use crate::{
        Navigation, Visibility,
        controller::{RoomLine, Snapshot},
    };
    use slint::Model;
    i_slint_backend_testing::init_no_event_loop();
    let ui = Postroom::new().unwrap();
    ui.window().set_size(slint::PhysicalSize::new(1180, 790));
    ui.show().unwrap();
    let state = Ui::default();
    let navigation = Navigation::default();
    let visibility = Visibility::default();
    let mut frame = Snapshot::default();
    frame.signed_in = true;
    frame.selection.team = "team".into();
    frame.selection.room(Some("a".into()));
    frame.selection.thread(Some("root".into()));
    frame.draft.text = "~pri".into();
    frame.reply_draft.text = "keep the reply".into();
    frame.rooms = ["a", "b"]
        .into_iter()
        .map(|id| RoomLine {
            id: id.into(),
            name: id.into(),
            detail: String::new(),
            last_post_at: 0,
            direct: false,
            unread: 0,
            mentions: 0,
        })
        .collect();
    crate::render(&ui, &state, &navigation, &visibility, frame.clone().into());
    let tools = ui.global::<ComposerTools>();
    let cancelled = Rc::new(RefCell::new([false, false]));
    let observed = cancelled.clone();
    let reply_lookup = Rc::new(RefCell::new(Lookup::default()));
    let on_cancel = reply_lookup.clone();
    tools.on_cancel(move |reply| {
        observed.borrow_mut()[usize::from(reply)] = true;
        if reply {
            on_cancel.borrow_mut().invalidate();
        }
    });
    let seed = || {
        for reply in [false, true] {
            show_results(
                &ui,
                reply,
                19,
                vec![ComposerChoice {
                    label: "~private-b".into(),
                    detail: "Private channel title".into(),
                    value: "~private-b".into(),
                }],
                0,
            );
        }
        assert_eq!(tools.get_channel().choices.row_count(), 1);
        assert_eq!(tools.get_reply().choices.row_count(), 1);
        *cancelled.borrow_mut() = [false, false];
    };
    frame.rooms.pop();
    for stale_navigation in [false, true] {
        seed();
        // A current frame fences the membership itself. A superseded frame
        // cannot replace the view, so only cancellation advances the serial.
        let serial = if stale_navigation {
            reply_lookup.borrow().serial.clone()
        } else {
            Arc::new(AtomicI32::new(19))
        };
        let late = CompletionTicket {
            epoch: frame.epoch,
            membership: frame.membership_revision,
            team: frame.selection.team.clone(),
            destination: frame.selection.destination(true).unwrap(),
            request: serial.load(Ordering::Relaxed),
            serial,
        };
        frame.membership_revision += 1;
        if stale_navigation {
            crate::next_navigation(&navigation);
        }
        crate::render(&ui, &state, &navigation, &visibility, frame.clone().into());
        assert_eq!(tools.get_channel().choices.row_count(), 0);
        assert_eq!(tools.get_reply().choices.row_count(), 0);
        assert_eq!(*cancelled.borrow(), [true, true]);
        late.publish(
            &ui,
            &state,
            vec![ComposerChoice {
                label: "~private-b".into(),
                detail: "Private channel title".into(),
                value: "~private-b".into(),
            }],
            0,
        );
        assert_eq!(tools.get_reply().choices.row_count(), 0);
        assert_eq!(ui.get_draft(), "~pri");
        assert_eq!(ui.get_reply_draft(), "keep the reply");
    }
}

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered composer controls"]
fn attachment_paste_respects_focus_text_selection_marked_text_and_navigation() {
    use crate::{
        Command, Navigation, Visibility, controller::Snapshot, media::AttachmentSelection,
    };
    use i_slint_backend_testing::{ElementHandle, mock_elapsed_time};
    use slint::platform::PointerEventButton;
    use std::cell::Cell;

    assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
    i_slint_backend_testing::init_no_event_loop(); // Clipboard calls use test-backend memory.
    let ui = Postroom::new().unwrap();
    ui.window().set_size(slint::PhysicalSize::new(1180, 760));
    ui.show().unwrap();
    let state = Ui::default();
    let navigation = Navigation::default();
    let mut frame = Snapshot::default();
    frame.signed_in = true;
    frame.server = "https://fixture.example/".into();
    frame.selection.team = "test-team".into();
    frame.selection.room(Some("room".into()));
    frame.selection.thread(Some("root".into()));
    crate::render(
        &ui,
        &state,
        &navigation,
        &Visibility::default(),
        frame.into(),
    );
    let (commands, mut received) = tokio::sync::mpsc::unbounded_channel();
    let mode = Rc::new(Cell::new(0));
    let calls = Rc::new(Cell::new(0));
    let reads = calls.clone();
    let clipboard = mode.clone();
    let move_route = navigation.clone();
    crate::media::wire_paste_with(&ui, &state, &commands, &navigation, move |_| {
        reads.set(reads.get() + 1);
        if clipboard.get() == 0 {
            return Ok(None);
        }
        if clipboard.get() == 2 {
            crate::next_navigation(&move_route);
        }
        Ok(Some(AttachmentSelection::Files {
            paths: vec!["/isolated/Résumé.txt".into()],
            pasted: true,
        }))
    });

    let tick = || mock_elapsed_time(Duration::from_millis(32));
    let key = |event| ui.window().dispatch_event(event);
    let down = |text: &str| key(WindowEvent::KeyPressed { text: text.into() });
    let up = |text: &str| key(WindowEvent::KeyReleased { text: text.into() });
    let press = |text: &str| {
        down(text);
        up(text);
        tick();
    };
    let command = |text: &str| {
        down("\u{11}");
        press(text);
        up("\u{11}");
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
    press("copied");
    command("a");
    command("c");
    press("replace this");
    command("a");
    command("v");
    assert_eq!(ui.get_draft(), "copied");
    assert_eq!(calls.get(), 1);
    assert!(received.try_recv().is_err());

    click("Reply message");
    press("Keep the reply");
    command("a");
    mode.set(1);
    down("\u{11}");
    down("м");
    key(WindowEvent::KeyPressRepeated { text: "м".into() });
    up("м");
    up("\u{11}");
    tick();
    assert_eq!(calls.get(), 2);
    assert_eq!(ui.get_reply_draft(), "Keep the reply");
    assert!(matches!(
        received.try_recv().unwrap(),
        Command::PickAttachments(_, AttachmentSelection::Files { pasted: true, .. })
    ));
    assert!(received.try_recv().is_err());
    press("x");
    assert_eq!(
        ui.get_reply_draft(),
        "x",
        "paste must preserve the editor's selection"
    );

    key(WindowEvent::internal(InternalKeyEvent {
        event_type: KeyEventType::UpdateComposition,
        preedit_text: "にほ".into(),
        ..Default::default()
    }));
    command("v");
    assert_eq!(calls.get(), 2);
    assert_eq!(ui.get_reply_draft(), "x");
    insert(&ui, "日本".into(), KeyEventType::CommitComposition);
    tick();
    assert_eq!(ui.get_reply_draft(), "x日本");

    click("Attach file to reply");
    command("v");
    assert_eq!(calls.get(), 2);

    click("Reply message");
    mode.set(2);
    command("v");
    assert_eq!(calls.get(), 3);
    assert!(
        received.try_recv().is_err(),
        "navigation during clipboard read must fence the payload"
    );
    assert_eq!(ui.get_reply_draft(), "x日本");
}

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered composer controls"]
fn f6_switches_visible_editors_and_respects_popup_priority() {
    use i_slint_backend_testing::{ElementHandle, mock_elapsed_time};
    use slint::platform::{Key, PointerEventButton};

    assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
    i_slint_backend_testing::init_no_event_loop();
    let ui = Postroom::new().unwrap();
    // Use the production token parser so an outstanding @ query blocks
    // switching even before its choices have arrived.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    wire(
        &ui,
        runtime.handle().clone(),
        ClientSlot::default(),
        Ui::default(),
    );
    ui.window().set_size(slint::PhysicalSize::new(1180, 700));
    ui.show().unwrap();
    ui.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    ui.set_signed_in(true);
    ui.set_selected_team("team".into());
    ui.set_selected_room("room".into());
    ui.set_thread_root("parent".into());
    let weak = ui.as_weak();
    ui.on_close_thread(move || weak.unwrap().set_thread_root("".into()));
    ui.on_send_post(|_| panic!("F6 must not send a post"));
    ui.on_send_reply(|_| panic!("F6 must not send a reply"));
    ui.set_quick_switch_captures_shortcut(true);
    ui.on_quick_switch_shortcut_allowed(|| true);
    ui.on_quick_switch_current(|_| true);
    let quick_query = Rc::new(RefCell::new(SharedString::default()));
    let observed = quick_query.clone();
    ui.on_filter_quick_rooms(move |rooms, query| {
        *observed.borrow_mut() = query;
        rooms
    });
    ui.global::<ComposerTools>().on_search(|_, _, _, _| 17);

    let tick = || {
        mock_elapsed_time(Duration::from_millis(32));
        mock_elapsed_time(Duration::from_millis(32));
    };
    let down = |text: &str| {
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: text.into() })
    };
    let up = |text: &str| {
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: text.into() })
    };
    let press = |text: &str| {
        down(text);
        up(text);
        tick();
    };
    let modified = |modifier: &str, text: &str| {
        down(modifier);
        press(text);
        up(modifier);
    };
    let click = |label| {
        ElementHandle::find_by_accessible_label(&ui, label)
            .next()
            .unwrap_or_else(|| panic!("Missing {label}"))
            .mock_single_click(PointerEventButton::Left);
        tick();
    };
    let f6: SharedString = Key::F6.into();
    let shift: SharedString = Key::Shift.into();
    let command: SharedString = Key::Control.into();
    let escape: SharedString = Key::Escape.into();

    tick();
    click("Message");
    press("channel");
    modified(&command, "a");
    down(&f6);
    tick();
    ui.window()
        .dispatch_event(WindowEvent::KeyPressRepeated { text: f6.clone() });
    up(&f6);
    tick();
    press("reply");
    modified(&command, "a");
    modified(&shift, &f6);
    assert_eq!(ui.get_draft(), "channel");
    assert_eq!(ui.get_reply_draft(), "reply");
    press("channel edit");
    assert_eq!(ui.get_draft(), "channel edit");
    press(&f6);
    press("reply edit");
    assert_eq!(ui.get_reply_draft(), "reply edit");
    assert_eq!(ui.get_selected_room(), "room");
    assert_eq!(ui.get_thread_root(), "parent");

    // A pending query and its shown choices both keep focus in the reply.
    press(" @ri");
    press(&f6);
    show_results(
        &ui,
        true,
        17,
        vec![ComposerChoice {
            label: "@river".into(),
            value: "@river".into(),
            ..Default::default()
        }],
        0,
    );
    tick();
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "@river")
            .next()
            .is_some()
    );
    press(&f6);
    press(&escape);
    assert_eq!(ui.get_thread_root(), "parent");
    assert_eq!(ui.get_reply_draft(), "reply edit @ri");

    ui.window()
        .dispatch_event(WindowEvent::internal(InternalKeyEvent {
            event_type: KeyEventType::UpdateComposition,
            preedit_text: "にほ".into(),
            ..Default::default()
        }));
    press(&f6);
    insert(&ui, "日本".into(), KeyEventType::CommitComposition);
    tick();
    assert_eq!(ui.get_reply_draft(), "reply edit @ri日本");

    modified(&command, "k");
    press(&f6);
    press("search text");
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Find a conversation")
            .next()
            .is_some()
    );
    assert_eq!(ui.get_draft(), "channel edit");
    assert_eq!(ui.get_reply_draft(), "reply edit @ri日本");
    assert_eq!(quick_query.borrow().as_str(), "search text");
    press(&escape);
    assert_eq!(ui.get_thread_root(), "parent");

    ui.window().set_size(slint::PhysicalSize::new(680, 640));
    tick();
    click("Reply message");
    modified(&command, "a");
    modified(&shift, &f6);
    press("compact reply");
    assert_eq!(ui.get_draft(), "channel edit");
    assert_eq!(ui.get_reply_draft(), "compact reply");
    press(&escape);
    assert_eq!(ui.get_thread_root(), "");

    ui.window().set_size(slint::PhysicalSize::new(1180, 700));
    tick();
    click("Message");
    modified(&command, "a");
    press(&f6);
    press("channel without thread");
    assert_eq!(ui.get_draft(), "channel without thread");
    assert_eq!(ui.get_reply_draft(), "compact reply");
    assert_eq!(ui.get_selected_team(), "team");
    assert_eq!(ui.get_selected_room(), "room");
    assert_eq!(ui.get_thread_root(), "");
}
