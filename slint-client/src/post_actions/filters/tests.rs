use super::*;
use crate::{
    AppearanceSettings, Postroom,
    post_actions::{Query, wire_actions},
};
use mm_client::{Client, Post};
use slint::{ComponentHandle, Model};

#[test]
fn generated_operators_preserve_manual_query_and_reject_conflicts() {
    let filters = SearchFilters {
        team: "team".into(),
        author: username(" @Writer.Name ").unwrap(),
        day: Some(day_window(date("2024-02-29").unwrap(), 0, 86_400_000, 19_800).unwrap()),
        ..Default::default()
    };
    let raw = r#"in:town-square "срок from:буква" -"не готово" -from:other"#;
    let plan = filters.prepare(raw).unwrap();
    assert_eq!(plan.terms, format!("from:writer.name on:2024-02-29 {raw}"));
    assert_eq!(plan.team.as_deref(), Some("team"));
    assert_eq!(plan.offset, Some(19_800));
    assert!(matches!(
        filters.prepare("FROM:someone заметка"),
        Err("operator-conflict")
    ));
    assert!(matches!(
        filters.prepare("слово -before:2024-04-01"),
        Err("operator-conflict")
    ));
    assert!(matches!(
        filters.prepare("слово \"незакрыто from:someone"),
        Err("operator-conflict")
    ));
    assert!(matches!(username("alice in:public"), Err("author")));
    assert!(matches!(username("@"), Err("author")));
    let plan = SearchFilters::default().prepare(raw).unwrap();
    assert_eq!(plan.terms, raw);
    assert!(plan.team.is_none());
    assert!(plan.offset.is_none());
}

#[test]
fn local_days_validate_calendar_and_trim_dst_windows_at_exact_boundaries() {
    for invalid in [
        "2025-02-29",
        "2024-02-30",
        "2024-2-01",
        "2024-01-01:00",
        "0000-01-01",
    ] {
        assert_eq!(date(invalid), Err("date"), "{invalid}");
    }
    let bounds = [
        ("2024-03-10", 23, -18_000, "on:2024-03-10"),
        (
            "2024-11-03",
            25,
            -14_400,
            "after:2024-11-02 before:2024-11-05",
        ),
    ];
    for (input, hours, offset, expected) in bounds {
        let start = 100_000;
        let end = start + hours * 3_600_000;
        let day = day_window(date(input).unwrap(), start, end, offset).unwrap();
        let filters = SearchFilters {
            team: "team".into(),
            day: Some(day),
            author: "writer".into(),
            channel: Some(Channel {
                id: "target".into(),
                label: "Same title".into(),
            }),
        };
        let plan = filters.prepare("").unwrap();
        assert_eq!(plan.terms, format!("from:writer {expected}"));
        assert_eq!(plan.offset, Some(offset));
        let mut page = ActionPage {
            posts: vec![
                post("before", "target", "writer", start - 1),
                post("first", "target", "writer", start),
                post("other-channel", "different-id", "writer", start),
                post("other-author", "target", "someone", start),
                post("last", "target", "writer", end - 1),
                post("after", "target", "writer", end),
            ],
            has_more: true,
            search_order: vec!["before".into(), "first".into(), "after".into()],
        };
        plan.restrict(&mut page);
        assert_eq!(
            page.posts
                .iter()
                .map(|post| post.id.as_str())
                .collect::<Vec<_>>(),
            ["first", "last"]
        );
        assert_eq!(page.search_order, ["before", "first", "after"]);
        assert!(page.has_more);
    }
}

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for search filter controls"]
fn compact_filter_draft_can_cancel_and_invalid_apply_keeps_exact_search() {
    use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
    use slint::platform::WindowEvent;
    use std::io::{Read, Write};
    use std::time::Duration;

    i_slint_backend_testing::init_no_event_loop();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}/", listener.local_addr().unwrap());
    let fixture = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            socket.read_exact(&mut byte).unwrap();
            request.push(byte[0]);
        }
        assert!(request.starts_with(b"GET /api/v4/users/me HTTP/1.1"));
        let body = r#"{"id":"reader","username":"reader"}"#;
        write!(socket, "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\nContent-Type: application/json\r\n\r\n{body}", body.len()).unwrap();
    });
    let client = runtime
        .block_on(Client::resume(&address, "synthetic-token"))
        .unwrap();
    fixture.join().unwrap();
    let ui = Postroom::new().unwrap();
    ui.window().set_size(slint::PhysicalSize::new(640, 500));
    ui.show().unwrap();
    ui.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    ui.set_signed_in(true);
    ui.set_selected_team("team".into());
    ui.set_selected_room("target".into());
    ui.set_channel_name("Target channel".into());
    let actions = wire_actions(
        &ui,
        runtime.handle().clone(),
        move || Some((client.clone(), 1)),
        |_| {},
        |_, _| {},
        |_, _| {},
    );
    let global = ui.global::<PostActions>();
    let frame = || mock_elapsed_time(Duration::from_millis(32));
    let button = |label: &str| {
        ElementHandle::find_by_accessible_label(&ui, label)
            .find(|element| element.accessible_role() == Some(AccessibleRole::Button))
            .unwrap_or_else(|| panic!("missing {label}"))
    };
    let raw = r#""точная фраза" -from:other"#;
    slint::select_bundled_translation("en").unwrap();
    for theme in ["light", "dark"] {
        ui.global::<AppearanceSettings>().set_theme(theme.into());
        global.invoke_show_search();
        frame();
        global.set_query(raw.into());
        global.set_searched(true);
        {
            let mut state = actions.state.borrow_mut();
            state.query = Some(Query::Search(raw.into()));
            state.search.team = Some("team".into());
            state.rows = vec![post("kept", "target", "writer", 1)];
            state.has_more = true;
            state.next_page = 2;
        }
        actions.render(&ui);
        let generation = actions.state.borrow().request;
        button("Search filters").invoke_accessible_default_action();
        frame();
        assert!(global.get_filters_open());
        global.set_filter_date("2025-02-29".into());
        button("Apply").invoke_accessible_default_action();
        frame();
        assert_eq!(global.get_filter_error(), "date");
        ui.window().dispatch_event(WindowEvent::KeyPressed {
            text: "\u{1b}".into(),
        });
        ui.window().dispatch_event(WindowEvent::KeyReleased {
            text: "\u{1b}".into(),
        });
        frame();
        assert!(global.get_visible());
        assert!(!global.get_filters_open());
        assert_eq!(global.get_query(), raw);
        assert_eq!(global.get_rows().row_data(0).unwrap().id, "kept");
        assert_eq!(actions.state.borrow().next_request().unwrap().1, 2);
        assert!(actions.state.borrow().accepts_read(generation));
    }
    let submitted = Rc::new(std::cell::RefCell::new(Vec::new()));
    let copied = submitted.clone();
    global.on_submit_search(move |text| copied.borrow_mut().push(text.to_string()));
    button("Search filters").invoke_accessible_default_action();
    frame();
    global.set_filter_author("@writer".into());
    global.set_filter_use_channel(true);
    button("Apply").invoke_accessible_default_action();
    frame();
    assert!(!global.get_filters_open());
    assert!(global.get_filters_active());
    assert_eq!(submitted.borrow().as_slice(), [raw]);
    assert_eq!(
        actions.state.borrow().filters.prepare(raw).unwrap().terms,
        format!("from:writer {raw}")
    );
    assert_eq!(
        actions.state.borrow().filters.channel.as_ref().unwrap().id,
        "target"
    );
    button("Clear search field").invoke_accessible_default_action();
    frame();
    assert!(global.get_query().is_empty());
    assert!(!global.get_filters_active());
    assert_eq!(global.get_rows().row_count(), 0);

    global.set_query(raw.into());
    {
        let mut state = actions.state.borrow_mut();
        state.query = Some(Query::Search(raw.into()));
        state.search.team = Some("team".into());
        state.rows = vec![post("old-team", "target", "writer", 1)];
    }
    actions.render(&ui);
    global.invoke_open_filters();
    ui.set_selected_team("other-team".into());
    frame();
    assert!(!global.get_filters_open());
    assert!(global.get_rows().row_count() == 0);
    ui.hide().unwrap();
}

fn post(id: &str, channel: &str, author: &str, created_at: i64) -> Post {
    Post {
        id: id.into(),
        channel_id: channel.into(),
        root_id: String::new(),
        user_id: author.into(),
        author: author.into(),
        body: id.into(),
        created_at,
        edited_at: 0,
        pinned: false,
        system: false,
        reply_count: 0,
        pending_id: String::new(),
        files: vec![],
        reactions: vec![],
    }
}
