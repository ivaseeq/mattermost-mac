use super::*;
use crate::post_actions::{Query, wire_actions};
use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
use mm_client::{ActionPage, Post};
use slint::{LogicalPosition, Model, PhysicalSize, platform::WindowEvent};
use std::{cell::RefCell, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot},
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered search controls"]
async fn return_to_search_restores_second_page_scroll_and_focus_and_fences_revocation() {
    i_slint_backend_testing::init_no_event_loop();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}/", listener.local_addr().unwrap());
    let (membership, mut requests) = mpsc::channel(1);
    let fixture = tokio::spawn(async move {
        loop {
            let (connection, _) = listener.accept().await.unwrap();
            answer(connection, &membership).await;
        }
    });
    let client = Client::resume(&server, "synthetic-token").await.unwrap();
    let ui = Postroom::new().unwrap();
    ui.window().set_size(PhysicalSize::new(640, 500));
    ui.show().unwrap();
    ui.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    ui.set_signed_in(true);
    ui.set_selected_team("team".into());
    ui.set_selected_room("original-room".into());

    let opened = Rc::new(RefCell::new(Vec::new()));
    let logged = opened.clone();
    let actions = wire_actions(
        &ui,
        tokio::runtime::Handle::current(),
        move || Some((client.clone(), 1)),
        move |id| logged.borrow_mut().push(id),
        |_, _| {},
        |_, _| {},
    );
    let panel = ui.global::<PostActions>();
    let frame = || mock_elapsed_time(Duration::from_millis(32));
    let button = |label: &str| {
        ElementHandle::find_by_accessible_label(&ui, label)
            .find(|item| item.accessible_role() == Some(AccessibleRole::Button))
    };
    let seed_search = || {
        panel.invoke_show_search();
        panel.set_query("from:author exact terms".into());
        panel.set_searched(true);
        {
            let mut state = actions.state.borrow_mut();
            state.query = Some(Query::Search(panel.get_query().into()));
            state.search.team = Some("team".into());
            state.accept(page(0..8), None, 0, 0);
            state.accept(page(8..20), None, 1, 0);
            state.search.paging_started = true;
        }
        actions.render(&ui);
        frame();
    };
    seed_search();
    panel.invoke_close();
    frame();
    assert!(button("Back to search results").is_none());
    seed_search();

    let target = "Open original by Author 12";
    let visible_target =
        || button(target).filter(|item| (130.0..385.0).contains(&item.absolute_position().y));
    for _ in 0..18 {
        if visible_target().is_some() {
            break;
        }
        ui.window().dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(420., 270.),
            delta_x: 0.,
            delta_y: -95.,
        });
        frame();
    }
    let selected = visible_target().expect("second-page row must scroll into the viewport");
    let saved_y = selected.absolute_position().y;
    selected.mock_single_click(slint::platform::PointerEventButton::Left);
    frame();
    assert_eq!(opened.borrow().as_slice(), ["post-12"]);
    assert_eq!(panel.get_rows().row_count(), 0);
    assert!(panel.get_search_scroll() > 0.0);
    assert!(button("Back to search results").is_some());
    ui.set_selected_room("target-room".into()); // Same team after the jump.

    let returning = actions.begin_return().unwrap();
    next_membership(&mut requests).await.send(true).unwrap();
    returning.await;
    for _ in 0..3 {
        frame();
    }
    assert_eq!(panel.get_query(), "from:author exact terms");
    assert_eq!(panel.get_rows().row_count(), 20);
    assert_eq!(actions.state.borrow().next_request().unwrap().1, 2);
    let restored_y = visible_target().unwrap().absolute_position().y;
    assert!(
        (saved_y - restored_y).abs() <= 1.,
        "{saved_y} vs {restored_y}"
    );

    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: "\n".into() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text: "\n".into() });
    frame();
    assert_eq!(opened.borrow().as_slice(), ["post-12", "post-12"]);

    let denied = actions.begin_return().unwrap();
    next_membership(&mut requests).await.send(false).unwrap();
    denied.await;
    assert!(!panel.get_visible());
    assert!(!panel.get_can_return_to_results());
    assert_eq!(panel.get_rows().row_count(), 0);

    seed_search();
    panel.invoke_open_result("post-12".into());
    let superseded = actions.begin_return().unwrap();
    let reply = next_membership(&mut requests).await;
    panel.invoke_membership_changed(true, true);
    reply.send(true).unwrap();
    superseded.await;
    assert!(!panel.get_visible());
    assert!(!panel.get_can_return_to_results());
    assert_eq!(panel.get_rows().row_count(), 0);

    seed_search();
    panel.invoke_open_result("post-12".into());
    frame();
    button("Dismiss search results")
        .unwrap()
        .invoke_accessible_default_action();
    frame();
    assert!(button("Back to search results").is_none());
    assert!(panel.get_query().is_empty());
    assert!(actions.begin_return().is_none());
    assert!(actions.state.borrow().rows.is_empty());

    seed_search();
    panel.invoke_open_result("post-12".into());
    ui.set_selected_team("other-team".into());
    frame();
    assert!(actions.begin_return().is_none());
    assert!(!panel.get_can_return_to_results());
    assert_eq!(panel.get_rows().row_count(), 0);
    ui.hide().unwrap();
    fixture.abort();
}

fn page(ids: std::ops::Range<usize>) -> ActionPage {
    let posts: Vec<_> = ids
        .map(|id| Post {
            id: format!("post-{id}"),
            channel_id: "target-room".into(),
            root_id: String::new(),
            user_id: "reader".into(),
            author: format!("Author {id}"),
            body: format!("Exact search hit {id}"),
            created_at: 0,
            edited_at: 0,
            pinned: false,
            system: false,
            reply_count: 0,
            pending_id: String::new(),
            files: vec![],
            reactions: vec![],
        })
        .collect();
    ActionPage {
        search_order: posts.iter().map(|post| post.id.clone()).collect(),
        posts,
        has_more: true,
    }
}

async fn next_membership(
    requests: &mut mpsc::Receiver<oneshot::Sender<bool>>,
) -> oneshot::Sender<bool> {
    tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .expect("no membership request")
        .unwrap()
}

async fn answer(connection: TcpStream, membership: &mpsc::Sender<oneshot::Sender<bool>>) {
    let mut connection = BufReader::new(connection);
    let mut method = String::new();
    connection.read_line(&mut method).await.unwrap();
    loop {
        let mut line = String::new();
        assert!(connection.read_line(&mut line).await.unwrap() > 0);
        if line == "\r\n" {
            break;
        }
    }
    let (status, body) = match method.trim_end() {
        "GET /api/v4/users/me HTTP/1.1" => ("200 OK", r#"{"id":"reader","username":"reader"}"#),
        "GET /api/v4/channels/target-room/members/reader HTTP/1.1" => {
            let (send, receive) = oneshot::channel();
            membership.send(send).await.unwrap();
            if receive.await.unwrap() {
                (
                    "200 OK",
                    r#"{"channel_id":"target-room","user_id":"reader"}"#,
                )
            } else {
                ("403 Forbidden", "{}")
            }
        }
        _ => panic!("unexpected request {method:?}"),
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let _ = connection.write_all(response.as_bytes()).await;
}
