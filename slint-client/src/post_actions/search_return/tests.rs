use super::*;
use crate::post_actions::{Query, wire_actions};
use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
use mm_client::{ActionPage, Client, Post};
use serde_json::{Value, json};
use slint::{LogicalPosition, Model, PhysicalSize, platform::WindowEvent};
use std::{cell::RefCell, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot},
};

impl Actions {
    // Start with an already loaded, hidden file search so the controller harness
    // can drive the actual return request and the Slint render in either order.
    pub(crate) fn parked_file_return(
        self: &Rc<Self>,
        window: &Postroom,
    ) -> impl Future<Output = ()> + use<> {
        let panel = window.global::<PostActions>();
        panel.invoke_show_search();
        panel.invoke_select_file_tab(true);
        panel.set_query("map".into());
        {
            let mut state = self.state.borrow_mut();
            state.query = Some(Query::Files("map".into()));
            state.search.team = Some(window.get_selected_team().into());
            state.file_rows = [
                ("private", "original", "mapA"),
                ("neighbor", "other", "mapB"),
            ]
            .into_iter()
            .map(|(room, post, file)| FileSearchHit {
                target: mm_client::FileSearchTarget {
                    channel_id: room.into(),
                    post_id: post.into(),
                    file_id: file.into(),
                },
                name: "map.gif".into(),
                thread_reply: false,
                created_at: 1,
            })
            .collect();
        }
        self.park_search(window, "mapA");
        self.begin_return().unwrap()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered search controls"]
async fn return_to_search_restores_second_page_scroll_and_focus_and_fences_revocation() {
    i_slint_backend_testing::init_no_event_loop();
    let (client, mut requests, fixture) = fixture().await;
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
    return_original_posts(&mut requests, 0..20).await;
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

    // A newer reading action wins over Back while the server is still
    // checking the parked search. Back remains available after dismissal.
    let pending = actions.begin_return().unwrap();
    return_original_posts(&mut requests, 0..20).await;
    let pending_membership = next_membership(&mut requests).await;
    ui.set_reader_access(true);
    ui.invoke_show_reading_mode(
        crate::PostRow {
            id: "local".into(),
            body: "A different message".into(),
            ..Default::default()
        },
        "channel".into(),
    );
    frame();
    assert!(ui.get_reading_open());
    let _ = pending_membership.send(true);
    pending.await;
    frame();
    assert!(ui.get_reading_open());
    assert!(!panel.get_visible());
    assert!(!panel.get_checking_return());
    assert!(panel.get_can_return_to_results());
    assert_eq!(panel.get_rows().row_count(), 0);
    assert!(actions.begin_return().is_none());
    ui.invoke_invalidate_reading_mode();
    frame();
    assert_eq!(panel.get_query(), "from:author exact terms");

    let denied = actions.begin_return().unwrap();
    return_original_posts(&mut requests, 0..20).await;
    next_membership(&mut requests).await.send(false).unwrap();
    denied.await;
    assert!(panel.get_visible());
    assert!(!panel.get_can_return_to_results());
    assert_eq!(panel.get_rows().row_count(), 0);

    seed_search();
    panel.invoke_open_result("post-12".into());
    let superseded = actions.begin_return().unwrap();
    return_original_posts(&mut requests, 0..20).await;
    let reply = next_membership(&mut requests).await;
    panel.invoke_membership_changed(true, true, "".into());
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn return_refreshes_edited_and_deleted_posts_and_rejects_obsolete_batches() {
    i_slint_backend_testing::init_no_event_loop();
    let (client, mut requests, fixture) = fixture().await;
    let ui = Postroom::new().unwrap();
    ui.set_signed_in(true);
    ui.set_selected_team("team".into());
    let actions = wire_actions(
        &ui,
        tokio::runtime::Handle::current(),
        move || Some((client.clone(), 1)),
        |_| {},
        |_, _| {},
        |_, _| {},
    );
    let panel = ui.global::<PostActions>();
    let seed_search = || {
        panel.invoke_show_search();
        panel.set_query("fixture".into());
        let mut state = actions.state.borrow_mut();
        state.query = Some(Query::Search("fixture".into()));
        state.search.team = Some("team".into());
        state.accept(page(0..5), None, 0, 0);
    };
    let contents = || {
        let rows = panel.get_rows();
        (0..rows.row_count())
            .map(|index| {
                let row = rows.row_data(index).unwrap();
                (row.id.to_string(), row.body.to_string())
            })
            .collect::<Vec<_>>()
    };

    // No WebSocket post event accompanies this server edit and delete.
    seed_search();
    panel.invoke_open_result("post-2".into());
    let refresh = actions.begin_return().unwrap();
    let reply = expect_posts(
        &mut requests,
        &["post-0", "post-1", "post-2", "post-3", "post-4"],
    )
    .await;
    reply
        .send((
            "200 OK",
            json!([
                wire_post("post-3", "neighbor", 0, 0),
                wire_post("post-2", "edited on server", 7, 0),
                wire_post("post-0", "deleted private text", 0, 8)
            ]),
        ))
        .unwrap();
    next_membership(&mut requests).await.send(true).unwrap();
    refresh.await;
    assert_eq!(
        contents(),
        [
            ("post-2".into(), "edited on server".into()),
            ("post-3".into(), "neighbor".into()),
        ]
    );
    assert_eq!(panel.get_return_focus_id(), "post-2");

    panel.invoke_open_result("post-2".into());
    let refresh = actions.begin_return().unwrap();
    expect_posts(&mut requests, &["post-2", "post-3"])
        .await
        .send(("200 OK", json!([wire_post("post-3", "neighbor", 0, 0)])))
        .unwrap();
    next_membership(&mut requests).await.send(true).unwrap();
    refresh.await;
    assert_eq!(contents(), [("post-3".into(), "neighbor".into())]);
    assert_eq!(panel.get_return_focus_id(), "post-3");
    assert_eq!(panel.get_return_focus_index(), 0);

    // The local Delete handler removes rows before calling invalidate_live.
    // Removing a preceding hit as well exposes index-only fallback mistakes.
    seed_search();
    panel.invoke_open_result("post-2".into());
    actions
        .state
        .borrow_mut()
        .rows
        .retain(|row| row.id != "post-0" && row.id != "post-2");
    actions.invalidate_live();
    let obsolete = actions.begin_return().unwrap();
    let reply = expect_posts(&mut requests, &["post-1", "post-3", "post-4"]).await;
    reply
        .send((
            "200 OK",
            json!([wire_post("post-3", "superseded private text", 0, 0)]),
        ))
        .unwrap();
    next_membership(&mut requests).await.send(true).unwrap();
    let read = actions.state.borrow().read.clone().unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !read.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    // The old HTTP reply is complete, but it has not reached the view yet.
    actions.invalidate_live();
    assert!(!panel.get_checking_return());
    assert!(panel.get_can_return_to_results());
    let retry = actions.begin_return().unwrap();
    obsolete.await;
    assert!(!panel.get_visible());
    assert!(panel.get_checking_return());
    assert!(contents().is_empty());

    expect_posts(&mut requests, &["post-1", "post-3", "post-4"])
        .await
        .send((
            "200 OK",
            json!([
                wire_post("post-4", "after successor", 0, 0),
                wire_post("post-3", "updated successor", 4, 0),
                wire_post("post-1", "before successor", 0, 0)
            ]),
        ))
        .unwrap();
    next_membership(&mut requests).await.send(true).unwrap();
    retry.await;
    assert_eq!(
        contents(),
        [
            ("post-1".into(), "before successor".into()),
            ("post-3".into(), "updated successor".into()),
            ("post-4".into(), "after successor".into()),
        ]
    );
    assert_eq!(panel.get_return_focus_id(), "post-3");
    assert_eq!(panel.get_return_focus_index(), 1);
    assert_eq!(actions.state.borrow().next_request().unwrap().1, 1);

    panel.invoke_open_result("post-3".into());
    let denied = actions.begin_return().unwrap();
    expect_posts(&mut requests, &["post-1", "post-3", "post-4"])
        .await
        .send(("403 Forbidden", json!({})))
        .unwrap();
    denied.await;
    assert!(contents().is_empty());
    assert!(!panel.get_visible());
    assert!(!panel.get_can_return_to_results());
    fixture.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_navigation_cannot_restore_a_superseded_search_body() {
    use crate::{Navigation, Ui, Visibility, controller::Snapshot, next_navigation, render};
    use std::sync::Arc;

    i_slint_backend_testing::init_no_event_loop();
    let (client, mut requests, fixture) = fixture().await;
    let ui = Postroom::new().unwrap();
    let state = Ui::default();
    let navigation = Navigation::default();
    let show = |intent, post_revision| {
        let mut view = Snapshot {
            signed_in: true,
            epoch: 1,
            intent,
            post_revision,
            ..Default::default()
        };
        view.selection.team = "team".into();
        view.selection.room = Some("target-room".into());
        render(
            &ui,
            &state,
            &navigation,
            &Visibility::default(),
            Arc::new(view),
        );
    };
    show(0, 0);
    let actions = wire_actions(
        &ui,
        tokio::runtime::Handle::current(),
        move || Some((client.clone(), 1)),
        |_| {},
        |_, _| {},
        |_, _| {},
    );
    let panel = ui.global::<PostActions>();
    panel.invoke_show_search();
    panel.set_query("fixture".into());
    {
        let mut view = actions.state.borrow_mut();
        view.query = Some(Query::Search("fixture".into()));
        view.search.team = Some("team".into());
        view.accept(page(0..1), None, 0, 0);
        view.accept(page(1..2), None, 1, 0);
        view.search.paging_started = true;
    }
    panel.invoke_open_result("post-1".into());
    let returning = actions.begin_return().unwrap();
    expect_posts(&mut requests, &["post-0", "post-1"])
        .await
        .send((
            "200 OK",
            json!([
                wire_post("post-0", "neighbor", 0, 0),
                wire_post("post-1", "removed while checking", 0, 0)
            ]),
        ))
        .unwrap();
    let member = next_membership(&mut requests).await;
    // The original jump had finished. A second route is waiting for HTTP
    // when the controller reports an edit/deletion with its previous intent.
    let pending = next_navigation(&navigation);
    show(0, 1);
    let _ = member.send(true);
    returning.await;
    assert_eq!(
        panel.get_rows().row_count(),
        0,
        "a superseded body was restored"
    );
    assert!(!panel.get_visible());
    assert!(panel.get_can_return_to_results());
    assert!(!panel.get_checking_return());
    assert!(actions.begin_return().is_none());
    show(pending, 1);
    let retry = actions.begin_return().unwrap();
    expect_posts(&mut requests, &["post-0", "post-1"])
        .await
        .send(("200 OK", json!([wire_post("post-0", "neighbor", 0, 0)])))
        .unwrap();
    next_membership(&mut requests).await.send(true).unwrap();
    retry.await;
    assert!(panel.get_visible());
    assert_eq!(panel.get_rows().row_count(), 1);
    assert_eq!(panel.get_rows().row_data(0).unwrap().body, "neighbor");
    assert_eq!(panel.get_return_focus_id(), "post-0");
    assert_eq!(actions.state.borrow().next_request().unwrap().1, 2);
    fixture.abort();
}

fn page(ids: std::ops::Range<usize>) -> ActionPage {
    let posts: Vec<_> = ids
        .map(|id| Post {
            id: format!("post-{id}"),
            channel_id: "target-room".into(),
            root_id: String::new(),
            user_id: format!("author-{id}"),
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

#[derive(Debug)]
enum Request {
    Posts(Vec<String>, oneshot::Sender<(&'static str, Value)>),
    Membership(oneshot::Sender<bool>),
}

async fn fixture() -> (Client, mpsc::Receiver<Request>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}/", listener.local_addr().unwrap());
    let (send, requests) = mpsc::channel(1);
    let task = tokio::spawn(async move {
        loop {
            let (connection, _) = listener.accept().await.unwrap();
            answer(connection, &send).await;
        }
    });
    let client = Client::resume(&server, "synthetic-token").await.unwrap();
    (client, requests, task)
}

async fn next_request(requests: &mut mpsc::Receiver<Request>) -> Request {
    tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .expect("no fixture request")
        .unwrap()
}

async fn next_membership(requests: &mut mpsc::Receiver<Request>) -> oneshot::Sender<bool> {
    let Request::Membership(reply) = next_request(requests).await else {
        panic!("expected one membership check");
    };
    reply
}

fn wire_post(id: &str, message: &str, edit_at: i64, delete_at: i64) -> Value {
    let number = id.strip_prefix("post-").unwrap();
    json!({
        "id": id, "channel_id": "target-room", "user_id": format!("author-{number}"), "message": message,
        "create_at": 0, "edit_at": edit_at, "delete_at": delete_at
    })
}

async fn expect_posts(
    requests: &mut mpsc::Receiver<Request>,
    ids: &[&str],
) -> oneshot::Sender<(&'static str, Value)> {
    let Request::Posts(post_ids, reply) = next_request(requests).await else {
        panic!("expected a batch of search results");
    };
    assert_eq!(post_ids, ids);
    reply
}

async fn return_original_posts(
    requests: &mut mpsc::Receiver<Request>,
    ids: std::ops::Range<usize>,
) {
    let Request::Posts(post_ids, reply) = next_request(requests).await else {
        panic!("expected batch of search results");
    };
    assert_eq!(
        post_ids,
        ids.map(|id| format!("post-{id}")).collect::<Vec<_>>()
    );
    let posts: Vec<_> = post_ids
        .iter()
        .map(|id| {
            wire_post(
                id,
                &format!("Exact search hit {}", id.trim_start_matches("post-")),
                0,
                0,
            )
        })
        .collect();
    reply.send(("200 OK", json!(posts))).unwrap();
}

async fn answer(connection: TcpStream, requests: &mpsc::Sender<Request>) {
    let mut connection = BufReader::new(connection);
    let mut method = String::new();
    connection.read_line(&mut method).await.unwrap();
    let mut length = 0;
    let mut no_cache = false;
    loop {
        let mut line = String::new();
        assert!(connection.read_line(&mut line).await.unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap();
            } else if name.eq_ignore_ascii_case("cache-control") {
                no_cache = value.contains("no-cache");
            }
        }
    }
    let mut payload = vec![0; length];
    connection.read_exact(&mut payload).await.unwrap();
    let (status, body) = match method.trim_end() {
        "GET /api/v4/users/me HTTP/1.1" => ("200 OK", json!({"id":"reader","username":"reader"})),
        "POST /api/v4/posts/ids HTTP/1.1" => {
            assert!(no_cache);
            let (send, receive) = oneshot::channel();
            requests
                .send(Request::Posts(
                    serde_json::from_slice(&payload).unwrap(),
                    send,
                ))
                .await
                .unwrap();
            receive.await.unwrap()
        }
        "POST /api/v4/users/ids HTTP/1.1" => {
            let ids: Vec<String> = serde_json::from_slice(&payload).unwrap();
            let profiles: Vec<_> = ids.iter().map(|id| json!({
                "id": id, "username": format!("Author {}", id.strip_prefix("author-").unwrap())
            })).collect();
            ("200 OK", json!(profiles))
        }
        "GET /api/v4/channels/target-room/members/reader HTTP/1.1" => {
            let (send, receive) = oneshot::channel();
            requests.send(Request::Membership(send)).await.unwrap();
            if receive.await.unwrap() {
                (
                    "200 OK",
                    json!({"channel_id":"target-room","user_id":"reader"}),
                )
            } else {
                ("403 Forbidden", json!({}))
            }
        }
        _ => panic!("unexpected request {method:?}"),
    };
    let body = body.to_string();
    let response = format!(
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let _ = connection.write_all(response.as_bytes()).await;
}
