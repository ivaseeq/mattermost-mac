use super::*;
use crate::{AppearanceSettings, post_actions::wire_actions};
use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
use mm_client::{Client, FileSearchTarget};
use serde_json::{Value, json};
use slint::{LogicalPosition, PhysicalSize, platform::WindowEvent};
use std::{
    cell::Cell,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot},
    time::timeout,
};

fn hit(index: usize, room: &str) -> FileSearchHit {
    FileSearchHit {
        target: FileSearchTarget {
            file_id: format!("file{index}"),
            post_id: format!("post{index}"),
            channel_id: room.into(),
        },
        name: format!("Report {index}.pdf"),
        created_at: 1_765_000_000_000,
        thread_reply: false,
    }
}

fn page(hits: Vec<FileSearchHit>, allowed: &[&str]) -> FileSearchPage {
    FileSearchPage {
        order: hits.iter().map(|hit| hit.target.file_id.clone()).collect(),
        hits,
        allowed_rooms: allowed.iter().map(|room| (*room).into()).collect(),
        can_probe_next: true,
    }
}

#[test]
fn file_pages_keep_order_on_retry_and_remove_revoked_retained_rows() {
    let mut state = ViewState {
        query: Some(Query::Files("report".into())),
        ..Default::default()
    };
    state.accept_files(
        page(
            vec![hit(0, "private"), hit(1, "joined")],
            &["private", "joined"],
        ),
        0,
    );
    assert!(state.fail_search_page(1, false));
    assert_eq!(state.next_request().unwrap().1, 1);
    let mut renamed = hit(1, "joined");
    renamed.name = "Report renamed.pdf".into();
    state.accept_files(
        page(vec![hit(2, "joined"), renamed.clone()], &["joined"]),
        1,
    );
    assert_eq!(state.file_rows, [renamed.clone(), hit(2, "joined")]);
    assert_eq!(state.next_request().unwrap().1, 2);
    state.accept_files(page(vec![hit(2, "joined"), renamed], &["joined"]), 2);
    assert_eq!(state.search.stop, Some("repeated"));
    assert!(state.next_request().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered search controls"]
async fn file_search_tabs_keyboard_and_back_keep_exact_file_and_fence_late_account() {
    i_slint_backend_testing::init_no_event_loop();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}/", listener.local_addr().unwrap());
    let (checks, mut memberships) = mpsc::channel(1);
    let fixture = tokio::spawn(async move {
        let fail_second_page = Arc::new(AtomicBool::new(true));
        loop {
            let (connection, _) = listener.accept().await.unwrap();
            tokio::spawn(serve(connection, checks.clone(), fail_second_page.clone()));
        }
    });
    let client = Client::resume(&address, "synthetic-token").await.unwrap();
    let ui = Postroom::new().unwrap();
    slint::select_bundled_translation("en").unwrap();
    ui.window().set_size(PhysicalSize::new(640, 500));
    ui.show().unwrap();
    ui.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    ui.set_signed_in(true);
    ui.set_selected_team("team".into());
    let epoch = Rc::new(Cell::new(1));
    let session = epoch.clone();
    let opened = Rc::new(std::cell::RefCell::new(Vec::new()));
    let log = opened.clone();
    let actions = wire_actions(
        &ui,
        tokio::runtime::Handle::current(),
        move || Some((client.clone(), session.get())),
        move |post| log.borrow_mut().push(post),
        |_, _| {},
        |_, _| {},
    );
    let panel = ui.global::<PostActions>();
    let frame = || mock_elapsed_time(Duration::from_millis(32));
    let button = |label: &str| {
        ElementHandle::find_by_accessible_label(&ui, label)
            .find(|item| item.accessible_role() == Some(AccessibleRole::Button))
    };
    let click = |label: &str| {
        button(label).unwrap().invoke_accessible_default_action();
        frame();
    };
    panel.invoke_show_search();
    panel.set_query("from:someone old query".into());
    frame();
    for theme in ["light", "dark"] {
        ui.global::<AppearanceSettings>().set_theme(theme.into());
        click("Files");
        assert!(panel.get_file_mode());
        panel.set_query("Report".into());
        click("Messages");
        assert_eq!(panel.get_query(), "from:someone old query");
    }
    click("Files");
    assert_eq!(panel.get_query(), "Report");

    for page in 0..2 {
        if page == 1 {
            actions.begin_file_fetch("Report".into(), 1).unwrap().await;
            assert!(panel.get_retry_search());
            assert_eq!(panel.get_rows().row_count(), 0);
            assert_eq!(actions.state.borrow().next_request().unwrap().1, 1);
        }
        let fetch = actions.begin_file_fetch("Report".into(), page).unwrap();
        assert_eq!(panel.get_rows().row_count(), 0);
        allow_membership(&mut memberships).await;
        fetch.await;
        frame();
    }
    assert_eq!(panel.get_rows().row_count(), 20);
    let visible = || {
        button("Open message for Report 12.pdf")
            .filter(|item| (153.0..392.0).contains(&item.absolute_position().y))
    };
    for _ in 0..20 {
        if visible().is_some() {
            break;
        }
        ui.window().dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(420., 280.),
            delta_x: 0.,
            delta_y: -95.,
        });
        frame();
    }
    let file = visible().expect("second-page row scrolls into view");
    let row_y = file.absolute_position().y;
    let selected = Rc::new(std::cell::RefCell::new(String::new()));
    let selection = selected.clone();
    // Drive the resulting future explicitly in the no-event-loop backend.
    panel.on_open_result(move |id| *selection.borrow_mut() = id.into());
    file.invoke_accessible_default_action();
    let id = selected.take();
    assert_eq!(id, "file12");
    let opening = actions.begin_open_file(&id).unwrap();
    allow_membership(&mut memberships).await;
    opening.await;
    assert_eq!(opened.borrow().as_slice(), ["post12"]);

    let returning = actions.begin_return().unwrap();
    assert_eq!(panel.get_rows().row_count(), 0);
    allow_membership(&mut memberships).await;
    returning.await;
    frame();
    frame();
    assert_eq!(panel.get_rows().row_count(), 20);
    assert_eq!(panel.get_query(), "Report");
    assert_eq!(panel.get_return_focus_id(), "file12");
    assert_eq!(actions.state.borrow().next_request().unwrap().1, 2);
    assert!((row_y - visible().unwrap().absolute_position().y).abs() <= 1.);
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: "\n".into() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text: "\n".into() });
    assert_eq!(selected.take(), "file12");

    // Revocation invalidates even a Back that already read all file metadata.
    let opening = actions.begin_open_file("file12").unwrap();
    allow_membership(&mut memberships).await;
    opening.await;
    let late_back = actions.begin_return().unwrap();
    let membership = timeout(Duration::from_secs(5), memberships.recv())
        .await
        .unwrap()
        .unwrap();
    panel.invoke_membership_changed(true, true, "".into());
    let _ = membership.send(());
    late_back.await;
    assert_eq!(panel.get_rows().row_count(), 0);
    assert!(!panel.get_can_return_to_results());

    panel.invoke_show_search();
    click("Files");
    panel.set_query("Report".into());
    let fetch = actions.begin_file_fetch("Report".into(), 0).unwrap();
    allow_membership(&mut memberships).await;
    fetch.await;

    let late_open = actions.begin_open_file("file2").unwrap();
    let membership = timeout(Duration::from_secs(5), memberships.recv())
        .await
        .unwrap()
        .unwrap();
    epoch.set(2);
    membership.send(()).unwrap();
    late_open.await;
    assert_eq!(opened.borrow().as_slice(), ["post12", "post12"]);
    assert_eq!(panel.get_rows().row_count(), 0);
    assert!(!panel.get_can_return_to_results());
    fixture.abort();
}

async fn allow_membership(memberships: &mut mpsc::Receiver<oneshot::Sender<()>>) {
    timeout(Duration::from_secs(5), memberships.recv())
        .await
        .unwrap()
        .unwrap()
        .send(())
        .unwrap();
}

async fn serve(
    connection: TcpStream,
    checks: mpsc::Sender<oneshot::Sender<()>>,
    fail_second_page: Arc<AtomicBool>,
) {
    let mut connection = BufReader::new(connection);
    let mut request = String::new();
    connection.read_line(&mut request).await.unwrap();
    let mut length = 0;
    loop {
        let mut header = String::new();
        connection.read_line(&mut header).await.unwrap();
        if header == "\r\n" {
            break;
        }
        assert!(!header.is_empty());
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    connection.read_exact(&mut body).await.unwrap();
    let response =
        match request.trim_end() {
            "GET /api/v4/users/me HTTP/1.1" => json!({"id":"self","username":"self"}),
            "POST /api/v4/teams/team/files/search HTTP/1.1" => {
                let params: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(params["terms"], "Report*");
                let page = params["page"].as_u64().unwrap();
                if page == 1 && fail_second_page.swap(false, Ordering::Relaxed) {
                    respond(
                        connection.into_inner(),
                        "503 Service Unavailable",
                        json!({}),
                    )
                    .await;
                    return;
                }
                let range = match page {
                    0 => 0..8,
                    1 => 8..20,
                    page => panic!("unexpected offset {page}"),
                };
                let mut order = Vec::new();
                let mut infos = serde_json::Map::new();
                for index in range {
                    let row = hit(index, "joined");
                    order.push(row.target.file_id.clone());
                    infos.insert(row.target.file_id.clone(), json!({
                    "id":row.target.file_id, "post_id":row.target.post_id, "channel_id":"joined"
                }));
                }
                json!({"order":order,"file_infos":infos})
            }
            "POST /api/v4/posts/ids HTTP/1.1" => {
                let ids: Vec<String> = serde_json::from_slice(&body).unwrap();
                assert!([8, 12, 20].contains(&ids.len()) || ids == ["post12"] || ids == ["post2"]);
                json!(
                    ids.iter()
                        .map(|id| {
                            let n = id.strip_prefix("post").unwrap();
                            json!({"id":id, "channel_id":"joined", "file_ids":[format!("file{n}")],
                    "user_id":"sender", "message":"ignored", "create_at":1})
                        })
                        .collect::<Vec<_>>()
                )
            }
            "GET /api/v4/channels/joined/members/self HTTP/1.1" => {
                let (send, wait) = oneshot::channel();
                checks.send(send).await.unwrap();
                if wait.await.is_err() {
                    return;
                }
                json!({"channel_id":"joined","user_id":"self"})
            }
            "GET /api/v4/users/me/channels HTTP/1.1" => json!([
                {"id":"joined","team_id":"team","type":"P","name":"room","display_name":"Room"}
            ]),
            line => {
                let n = line
                    .strip_prefix("GET /api/v4/files/file")
                    .unwrap()
                    .strip_suffix("/info HTTP/1.1")
                    .unwrap()
                    .parse::<usize>()
                    .unwrap();
                let row = hit(n, "joined");
                json!({"id":row.target.file_id,"post_id":row.target.post_id,
                "channel_id":"joined","name":row.name,"delete_at":0,"create_at":row.created_at})
            }
        };
    respond(connection.into_inner(), "200 OK", response).await;
}

async fn respond(mut connection: TcpStream, status: &str, response: Value) {
    let body = response.to_string();
    let reply = format!(
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let _ = connection.write_all(reply.as_bytes()).await;
}
