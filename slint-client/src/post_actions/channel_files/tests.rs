use super::*;
use crate::{AppearanceSettings, post_actions::wire_actions};
use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
use mm_client::Client;
use serde_json::json;
use slint::{
    PhysicalSize,
    platform::{PointerEventButton, WindowEvent},
};
use std::{
    cell::{Cell, RefCell},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    sync::{mpsc, oneshot},
    time::timeout,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered channel file controls"]
async fn channel_files_uses_exact_row_and_discards_late_results_after_room_or_session_change() {
    i_slint_backend_testing::init_no_event_loop();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}/", listener.local_addr().unwrap());
    let (access, mut membership) = mpsc::channel(1);
    let fixture = tokio::spawn(async move {
        loop {
            let (connection, _) = listener.accept().await.unwrap();
            let mut connection = BufReader::new(connection);
            let mut line = String::new();
            connection.read_line(&mut line).await.unwrap();
            loop {
                let mut header = String::new();
                connection.read_line(&mut header).await.unwrap();
                if header == "\r\n" {
                    break;
                }
                assert!(!header.is_empty());
            }
            let path = line
                .split_whitespace()
                .nth(1)
                .unwrap()
                .split('?')
                .next()
                .unwrap();
            let body = match path {
                "/api/v4/users/me" => json!({"id":"self","username":"self"}),
                "/api/v4/channels/room" => json!({"id":"room","team_id":"team","name":"room","display_name":"Room","type":"P"}),
                "/api/v4/channels/room/members/self" => {
                    let (send, wait) = oneshot::channel();
                    access.send(send).await.unwrap();
                    if wait.await.is_err() { continue; }
                    json!({"channel_id":"room","user_id":"self"})
                }
                "/api/v4/channels/room/posts" => json!({
                    "order":["postA","postB"], "posts":{"postA":post("A", 2), "postB":post("B", 1)}
                }),
                "/api/v4/posts/postA/files/info" => file("A"),
                "/api/v4/posts/postB/files/info" => file("B"),
                "/api/v4/posts/postB" => post("B", 1),
                other => panic!("unexpected request {other}"),
            }.to_string();
            let reply = format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = connection.into_inner().write_all(reply.as_bytes()).await;
        }
    });

    let client = Client::resume(&address, "synthetic-token").await.unwrap();
    let expected = (client.clone(), 1);
    let ui = Postroom::new().unwrap();
    slint::select_bundled_translation("en").unwrap();
    ui.window().set_size(PhysicalSize::new(640, 500));
    ui.show().unwrap();
    ui.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    ui.set_signed_in(true);
    ui.set_selected_team("team".into());
    ui.set_selected_room("room".into());
    let session = Rc::new(Cell::new(1));
    let current = session.clone();
    let opened = Rc::new(RefCell::new(Vec::new()));
    let log = opened.clone();
    let actions = wire_actions(
        &ui,
        tokio::runtime::Handle::current(),
        move || Some((client.clone(), current.get())),
        move |post| log.borrow_mut().push(post),
        |_, _| {},
        |_, _| {},
    );
    let panel = ui.global::<PostActions>();
    let frame = || mock_elapsed_time(Duration::from_millis(32));
    // Apply the initial team and room changes before the user can type.
    frame();
    let button = |label: &str| {
        ElementHandle::find_by_accessible_label(&ui, label)
            .filter(|item| item.accessible_role() == Some(AccessibleRole::Button))
            .collect::<Vec<_>>()
    };
    let show_files = || {
        panel.invoke_show_search();
        panel.invoke_select_file_tab(true);
        panel.set_query("existing file search".into());
        frame();
        assert_eq!(panel.get_query(), "existing file search");
        assert!(!button("Browse files in this channel").is_empty());
        assert!(actions.enter_channel_files(&ui));
    };
    for theme in ["light", "dark"] {
        ui.global::<AppearanceSettings>().set_theme(theme.into());
        show_files();
        if theme == "light" {
            panel.invoke_select_file_tab(true);
            frame();
            assert!(!panel.get_channel_files_mode());
            assert_eq!(panel.get_query(), "existing file search");
            assert!(actions.enter_channel_files(&ui));
        }
        let page = actions.begin_channel_file_page(false).unwrap();
        next_membership(&mut membership).await.send(()).unwrap();
        next_membership(&mut membership).await.send(()).unwrap();
        page.await;
        frame();
        assert_eq!(panel.get_rows().row_count(), 2);
        assert_eq!(panel.get_rows().row_data(1).unwrap().id, "fileB");
        let selected = Rc::new(RefCell::new(Vec::new()));
        let capture = selected.clone();
        panel.on_open_result(move |id| capture.borrow_mut().push(id.to_string()));
        button("Open message for Same.pdf")
            .into_iter()
            .nth(1)
            .unwrap()
            .mock_single_click(PointerEventButton::Left);
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: "\n".into() });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: "\n".into() });
        let chosen = selected.borrow();
        assert_eq!(chosen.as_slice(), ["fileB", "fileB"]);
        let opening = actions.begin_open_channel_file(&chosen[0]).unwrap();
        drop(chosen);
        next_membership(&mut membership).await.send(()).unwrap();
        let last = next_membership(&mut membership).await;
        if theme == "light" {
            last.send(()).unwrap();
            opening.await;
            assert_eq!(opened.borrow().as_slice(), ["postB"]);
            assert!(!panel.get_visible());
        } else {
            ui.set_selected_room("elsewhere".into());
            frame();
            let _ = last.send(());
            opening.await;
            assert_eq!(opened.borrow().as_slice(), ["postB"]);
            assert!(!panel.get_channel_files_mode());
            assert_eq!(panel.get_rows().row_count(), 0);
        }
    }

    ui.set_selected_room("room".into());
    // A notification can start a new route before a single snapshot changes.
    // Retire this exact click even if the room and account still match.
    show_files();
    let page = actions.begin_channel_file_page(false).unwrap();
    next_membership(&mut membership).await.send(()).unwrap();
    next_membership(&mut membership).await.send(()).unwrap();
    page.await;
    let opening = actions.begin_open_channel_file("fileB").unwrap();
    next_membership(&mut membership).await.send(()).unwrap();
    let last = next_membership(&mut membership).await;
    let state = crate::Ui::default();
    state.lock().unwrap().view = std::sync::Arc::new(crate::Snapshot {
        signed_in: true,
        epoch: expected.1,
        server: expected.0.server().into(),
        account: expected.0.me().username.clone(),
        ..Default::default()
    });
    let slot = crate::ClientSlot::default();
    *slot.lock().unwrap() = Some(expected.clone());
    let (tx, mut rx) = mpsc::unbounded_channel();
    let navigation = crate::Navigation::default();
    crate::notifications::dispatch_open(
        &ui,
        &state,
        &slot,
        &tx,
        &navigation,
        &expected,
        "notification".into(),
    );
    assert!(
        matches!(rx.try_recv(), Ok(crate::Command::OpenOriginal(1, 1, id, false)) if id == "notification")
    );
    let _ = last.send(());
    opening.await;
    assert_eq!(
        opened.borrow().as_slice(),
        ["postB"],
        "late channel file displaced notification"
    );
    assert!(!panel.get_visible());
    assert!(!panel.get_channel_files_mode());
    assert!(rx.try_recv().is_err());

    show_files();
    let revoked = actions.begin_channel_file_page(false).unwrap();
    next_membership(&mut membership).await.send(()).unwrap();
    let last = next_membership(&mut membership).await;
    panel.invoke_membership_changed(true, false, "".into());
    let _ = last.send(());
    revoked.await;
    assert!(!panel.get_channel_files_mode());
    assert_eq!(panel.get_rows().row_count(), 0);

    show_files();
    let late_page = actions.begin_channel_file_page(false).unwrap();
    next_membership(&mut membership).await.send(()).unwrap();
    let last = next_membership(&mut membership).await;
    session.set(2);
    last.send(()).unwrap();
    late_page.await;
    assert!(!panel.get_channel_files_mode());
    assert_eq!(panel.get_rows().row_count(), 0);
    fixture.abort();
}

fn post(letter: &str, time: i64) -> serde_json::Value {
    json!({"id":format!("post{letter}"),"channel_id":"room","file_ids":[format!("file{letter}")],"create_at":time,"delete_at":0})
}

fn file(letter: &str) -> serde_json::Value {
    json!([{"id":format!("file{letter}"),"post_id":format!("post{letter}"),"channel_id":"room","name":"Same.pdf","create_at":1_765_000_000_000i64,"delete_at":0}])
}

async fn next_membership(
    membership: &mut mpsc::Receiver<oneshot::Sender<()>>,
) -> oneshot::Sender<()> {
    timeout(Duration::from_secs(5), membership.recv())
        .await
        .unwrap()
        .unwrap()
}

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered channel file controls"]
fn channel_files_shows_boundary_warning_with_older_posts_available() {
    const WARNING: &str = "Some attachments from posts with the same timestamp may be skipped. Choose Older posts to continue.";
    i_slint_backend_testing::init_no_event_loop();
    let ui = Postroom::new().unwrap();
    slint::select_bundled_translation("en").unwrap();
    ui.window().set_size(PhysicalSize::new(640, 500));
    ui.show().unwrap();
    ui.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    ui.set_signed_in(true);
    let panel = ui.global::<PostActions>();
    panel.set_visible(true);
    panel.set_file_mode(true);
    panel.set_channel_files_mode(true);
    panel.set_searched(true);
    panel.set_has_more(true);
    let requested_older = Rc::new(Cell::new(false));
    let requested = requested_older.clone();
    panel.on_load_channel_files(move |older| requested.set(older));

    for theme in ["light", "dark"] {
        ui.global::<AppearanceSettings>().set_theme(theme.into());
        panel.set_channel_files_may_skip(true);
        mock_elapsed_time(Duration::from_millis(32));
        assert!(
            ElementHandle::find_by_accessible_label(&ui, WARNING)
                .next()
                .is_some()
        );
        requested_older.set(false);
        ElementHandle::find_by_accessible_label(&ui, "Load older posts for channel files")
            .find(|item| item.accessible_role() == Some(AccessibleRole::Button))
            .unwrap()
            .mock_single_click(PointerEventButton::Left);
        assert!(requested_older.get());
        panel.set_channel_files_may_skip(false);
        mock_elapsed_time(Duration::from_millis(32));
        assert!(
            ElementHandle::find_by_accessible_label(&ui, WARNING)
                .next()
                .is_none()
        );
    }
}
