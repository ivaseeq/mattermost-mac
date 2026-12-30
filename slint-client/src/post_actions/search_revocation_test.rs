use super::*;
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::Notify,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_retires_revoked_rows_before_pending_page_requests_finish() {
    i_slint_backend_testing::init_no_event_loop();
    for denial in [Some("403 Forbidden"), Some("404 Not Found"), None] {
        tokio::time::timeout(Duration::from_secs(5), check_early_revocation(denial))
            .await
            .unwrap_or_else(|_| {
                panic!("revocation did not render while requests were held: {denial:?}")
            });
    }
}

async fn check_early_revocation(denial: Option<&'static str>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}/", listener.local_addr().unwrap());
    let requests = Arc::new(RequestGates::default());
    let gates = requests.clone();
    let fixture = tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                next = listener.accept() => {
                    let (connection, _) = next.unwrap();
                    connections.spawn(respond(connection, denial, gates.clone()));
                }
                Some(result) = connections.join_next() => result.unwrap(),
            }
        }
    });

    let client = Client::resume(&address, "synthetic-token").await.unwrap();
    let ui = Postroom::new().unwrap();
    let actions = wire_actions(
        &ui,
        Handle::current(),
        move || Some((client.clone(), 1)),
        |_| panic!("opened a stale search result"),
        |_, _| {},
        |_, _| {},
    );
    let panel = ui.global::<PostActions>();
    panel.set_visible(true);
    panel.set_query("fixture".into());
    actions
        .begin_fetch(Query::Search("fixture".into()), 0)
        .unwrap()
        .await;

    let ids = || {
        let rows = panel.get_rows();
        (0..rows.row_count())
            .map(|index| rows.row_data(index).unwrap().id.to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(), ["a0", "c0", "a1"]);
    let (query, page) = actions.state.borrow().next_request().unwrap();
    assert_eq!(page, 1);
    let next = actions.begin_fetch(query, page).unwrap();
    tokio::pin!(next);
    // Neither gate is released until the model proves that A has disappeared.
    // On the old fetch loop, saved IDs alone prevent that model update.
    tokio::select! {
        () = &mut next => panic!("page completed before the held preferences response"),
        () = async {
            requests.saved_waiting.notified().await;
            if denial.is_some() {
                requests.room_waiting.notified().await;
            }
            while ids() != ["c0"] {
                tokio::task::yield_now().await;
            }
        } => {}
    }
    assert!(panel.get_busy());
    panel.invoke_open_result("a0".into());
    requests.release_room.notify_one();
    requests.release_saved.notify_one();
    next.await;
    assert_eq!(ids(), ["c0", "c1"]);
    assert!(!panel.get_busy());
    assert_eq!(actions.state.borrow().next_request().unwrap().1, 2);
    assert_eq!(
        actions.state.borrow().search.previous_order,
        if denial.is_some() {
            vec!["a2", "c1"]
        } else {
            vec!["c1"]
        },
    );
    panel.invoke_open_result("a1".into());
    fixture.abort();
}

#[derive(Default)]
struct RequestGates {
    page: AtomicUsize,
    saved_count: AtomicUsize,
    saved_waiting: Notify,
    room_waiting: Notify,
    release_saved: Notify,
    release_room: Notify,
}

async fn respond(connection: TcpStream, denial: Option<&str>, gates: Arc<RequestGates>) {
    let mut connection = BufReader::new(connection);
    let mut method = String::new();
    connection.read_line(&mut method).await.unwrap();
    let mut length = 0;
    loop {
        let mut header = String::new();
        assert!(connection.read_line(&mut header).await.unwrap() > 0);
        if header == "\r\n" {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap();
        }
    }
    let mut payload = vec![0; length];
    connection.read_exact(&mut payload).await.unwrap();
    let continuation = gates.page.load(Ordering::Acquire) == 1;
    let post = |id, channel| {
        json!({
            "id": id, "channel_id": channel, "user_id": "reader",
            "message": id, "create_at": 1
        })
    };
    let room = |id| json!({"id": id, "type": "P", "name": id, "display_name": id});
    let (status, body) = match method.trim_end() {
        "GET /api/v4/users/me HTTP/1.1" => ("200 OK", json!({"id":"reader","username":"reader"})),
        "GET /api/v4/users/me/preferences/flagged_post HTTP/1.1" => {
            if gates.saved_count.fetch_add(1, Ordering::Relaxed) == 1 {
                gates.saved_waiting.notify_one();
                gates.release_saved.notified().await;
            }
            ("200 OK", json!([]))
        }
        "POST /api/v4/posts/search HTTP/1.1" => {
            let query: Value = serde_json::from_slice(&payload).unwrap();
            let page = query["page"].as_u64().unwrap();
            gates.page.store(page as usize, Ordering::Release);
            let hits = match page {
                0 => vec![("a0", "a"), ("c0", "c"), ("a1", "a")],
                1 if denial.is_some() => vec![("a2", "a"), ("c1", "c")],
                1 => vec![("c1", "c")],
                _ => panic!("unexpected page {page}"),
            };
            let order: Vec<_> = hits.iter().map(|(id, _)| id).collect();
            let posts: serde_json::Map<_, _> = hits
                .iter()
                .map(|&(id, channel)| (id.to_owned(), post(id, channel)))
                .collect();
            ("200 OK", json!({"order":order,"posts":posts}))
        }
        "GET /api/v4/channels/a/members/reader HTTP/1.1" if continuation => {
            (denial.unwrap(), json!({}))
        }
        "GET /api/v4/channels/a/members/reader HTTP/1.1" => {
            ("200 OK", json!({"channel_id":"a","user_id":"reader"}))
        }
        "GET /api/v4/channels/c/members/reader HTTP/1.1" => {
            if continuation && denial.is_some() {
                gates.room_waiting.notify_one();
                gates.release_room.notified().await;
            }
            ("200 OK", json!({"channel_id":"c","user_id":"reader"}))
        }
        "GET /api/v4/users/me/channels HTTP/1.1" if denial.is_some() => {
            // A lagging directory must not undo the point denial.
            ("200 OK", json!([room("a"), room("c")]))
        }
        "GET /api/v4/users/me/channels HTTP/1.1" => ("200 OK", json!([room("c")])),
        _ => panic!("unexpected request {method:?}"),
    };
    let body = body.to_string();
    let response = format!(
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    connection.write_all(response.as_bytes()).await.unwrap();
}
