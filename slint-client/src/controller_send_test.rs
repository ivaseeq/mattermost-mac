use super::*;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};

const WAIT: Duration = Duration::from_secs(5);
const ROOM: &str = "test-room";
const USER: &str = "isolated-user";

async fn request(stream: &mut TcpStream) -> (String, String) {
    let mut buffer = Vec::new();
    loop {
        let mut bytes = [0; 1024];
        let n = stream.read(&mut bytes).await.unwrap();
        assert_ne!(n, 0);
        buffer.extend_from_slice(&bytes[..n]);
        let Some(end) = buffer.windows(4).position(|bytes| bytes == b"\r\n\r\n") else {
            continue;
        };
        let headers = std::str::from_utf8(&buffer[..end]).unwrap();
        let length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().unwrap())
            })
            .unwrap_or(0);
        if buffer.len() >= end + 4 + length {
            return (
                headers.lines().next().unwrap().to_owned(),
                String::from_utf8(buffer[end + 4..end + 4 + length].to_vec()).unwrap(),
            );
        }
    }
}

async fn json_reply(mut stream: TcpStream, body: Value) {
    let body = body.to_string();
    stream.write_all(format!(
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    ).as_bytes()).await.unwrap();
}

async fn finish(controller: &mut Controller) {
    let job = timeout(WAIT, controller.jobs.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    controller.complete(job);
}

#[tokio::test]
async fn accepted_reply_with_lost_response_survives_restart_without_duplicate_or_draft_loss() {
    timeout(WAIT * 2, async {
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = format!("http://{}/", server.local_addr().unwrap());
        let fixture = tokio::spawn(async move {
            let (mut conn, _) = server.accept().await.unwrap();
            assert!(
                request(&mut conn)
                    .await
                    .0
                    .starts_with("GET /api/v4/users/me ")
            );
            json_reply(conn, json!({"id": USER, "username":"fixture"})).await;

            let (mut conn, _) = server.accept().await.unwrap();
            let (line, body) = request(&mut conn).await;
            assert!(line.starts_with("POST /api/v4/posts "));
            let payload: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(payload["channel_id"], ROOM);
            assert_eq!(payload["root_id"], "thread-root");
            assert_eq!(payload["message"], "accepted once");
            assert_eq!(
                payload["props"]["postroom_pending_id"],
                payload["pending_post_id"]
            );
            let saved = json!({
                "id": "accepted-reply", "channel_id": ROOM, "root_id": "thread-root",
                "user_id": USER, "message": payload["message"], "create_at": 9,
                "props": payload["props"]
            });
            // Commit to fixture state but drop the connection before sending any response bytes.
            drop(conn);

            let (mut conn, _) = server.accept().await.unwrap();
            assert!(
                request(&mut conn)
                    .await
                    .0
                    .starts_with("GET /api/v4/users/me ")
            );
            json_reply(conn, json!({"id": USER, "username":"fixture"})).await;

            for show_receipt in [false, true] {
                let (mut conn, _) = server.accept().await.unwrap();
                let (line, _) = request(&mut conn).await;
                assert!(line.starts_with("GET /api/v4/channels/test-room/posts?per_page=60 "));
                let body = if show_receipt {
                    json!({"order":["accepted-reply"],"posts":{"accepted-reply":saved}})
                } else {
                    json!({"order":[],"posts":{}})
                };
                json_reply(conn, body).await;
            }
            assert!(
                timeout(Duration::from_millis(150), server.accept())
                    .await
                    .is_err()
            );
        });

        let temp = tempfile::tempdir().unwrap();
        let key = Destination {
            room: ROOM.into(),
            root: Some("thread-root".into()),
        };
        let open = || LocalState::open_at(temp.path(), &addr, USER).unwrap();
        let make = |client| {
            let mut controller = Controller {
                client: Some(client),
                store: Some(open()),
                writer: Some(DraftWriter::start(open(), || {}).unwrap()),
                ..Controller::default()
            };
            controller.workspace.known_rooms.insert(key.room.clone());
            controller.workspace.selection.room(Some(key.room.clone()));
            controller.workspace.selection.thread(key.root.clone());
            controller
        };
        let mut before = make(Client::resume(&addr, "synthetic-token").await.unwrap());
        before.send(
            key.clone(),
            Draft {
                text: "accepted once".into(),
                edit: 1,
            },
        );
        finish(&mut before).await;
        assert!(!before.snapshot().thread_delivery.attempt.is_empty());
        let newer = Draft {
            text: "new unsent edit".into(),
            edit: 2,
        };
        before.edit(&key, newer.clone());
        assert!(before.fence_drafts());
        let pending = open().pending_sends().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].body, "accepted once");
        assert_eq!(open().draft(ROOM, key.root.as_deref()), newer.text);
        drop(before);

        let mut after = make(Client::resume(&addr, "synthetic-token").await.unwrap());
        after.restore_attempts();
        after.ensure_draft(&key);
        after.command(Command::Discard(
            after.epoch,
            key.clone(),
            "stale-attempt".into(),
        ));
        after.command(Command::CheckDelivery(
            after.epoch,
            key.clone(),
            "stale-attempt".into(),
        ));
        assert!(after.jobs.is_empty());
        assert_eq!(open().pending_sends().unwrap(), pending);
        assert!(!after.snapshot().thread_delivery.attempt.is_empty());
        after.command(Command::CheckDelivery(
            after.epoch,
            key.clone(),
            pending[0].pending_id.clone(),
        ));
        finish(&mut after).await;
        assert!(
            !after.snapshot().thread_delivery.attempt.is_empty(),
            "missing receipt is not proof of failure"
        );
        assert_eq!(open().pending_sends().unwrap(), pending);
        after.command(Command::CheckDelivery(
            after.epoch,
            key.clone(),
            pending[0].pending_id.clone(),
        ));
        finish(&mut after).await;
        assert!(after.snapshot().thread_delivery.attempt.is_empty());
        assert!(open().pending_sends().unwrap().is_empty());
        assert_eq!(open().draft(ROOM, key.root.as_deref()), newer.text);
        assert_eq!(after.workspace.drafts.entries[&key].text, newer.text);
        // An old check action dispatched after confirmation has no send fallback.
        after.command(Command::CheckDelivery(
            after.epoch,
            key,
            pending[0].pending_id.clone(),
        ));
        assert!(after.jobs.is_empty());
        fixture.await.unwrap();
    })
    .await
    .unwrap();
}

#[test]
fn delivery_recovery_uses_check_action_without_overwriting_draft() {
    use crate::Postroom;
    use slint::{ComponentHandle, platform::WindowEvent};

    i_slint_backend_testing::init_no_event_loop();
    let ui = Postroom::new().unwrap();
    ui.window().set_size(slint::PhysicalSize::new(1180, 700));
    ui.show().unwrap();
    ui.set_signed_in(true);
    ui.set_selected_room(ROOM.into());
    ui.set_channel_delivery(DeliveryState {
        attempt: "attempt-a".into(),
        busy: false,
    });
    let checked = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let checks = checked.clone();
    ui.on_check_delivery(move |reply, id| {
        assert!(!reply);
        checks.borrow_mut().push(id.to_string());
    });
    let discarded = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let discards = discarded.clone();
    ui.on_discard_send(move |reply, id| {
        assert!(!reply);
        discards.borrow_mut().push(id.to_string());
    });
    ui.on_send_post(|_| panic!("check must not invoke send"));
    let key = |value: &str, down| {
        ui.window().dispatch_event(if down {
            WindowEvent::KeyPressed { text: value.into() }
        } else {
            WindowEvent::KeyReleased { text: value.into() }
        });
    };
    let press = |value: &str| {
        key(value, true);
        key(value, false);
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(32));
    };
    for _ in 0..40 {
        press("\t");
        press("a");
        if !ui.get_draft().is_empty() {
            break;
        }
    }
    assert_eq!(ui.get_draft(), "a");
    key("\u{11}", true);
    press("\n");
    key("\u{11}", false);
    assert_eq!(checked.borrow().as_slice(), ["attempt-a"]);
    assert_eq!(ui.get_draft(), "a");
    assert!(discarded.borrow().is_empty());
    ui.set_channel_delivery(DeliveryState {
        attempt: "attempt-a".into(),
        busy: true,
    });
    key("\u{11}", true);
    press("\n");
    key("\u{11}", false);
    assert_eq!(checked.borrow().len(), 1);

    // Optional debug build exercises the exact public accessible names by
    // mouse without assuming coordinates or changing production metadata.
    if option_env!("SLINT_EMIT_DEBUG_INFO") == Some("1") {
        use i_slint_backend_testing::ElementHandle;
        use slint::platform::PointerEventButton;
        let button = |label| {
            ElementHandle::find_by_accessible_label(&ui, label)
                .next()
                .unwrap_or_else(|| panic!("Missing {label}"))
        };
        assert_eq!(
            button("Waiting for delivery…").accessible_enabled(),
            Some(false)
        );
        ui.set_channel_delivery(DeliveryState {
            attempt: "attempt-a".into(),
            busy: false,
        });
        ui.set_draft("".into());
        button("Check delivery").mock_single_click(PointerEventButton::Left);
        assert_eq!(checked.borrow().as_slice(), ["attempt-a", "attempt-a"]);
        button("Discard pending send options").mock_single_click(PointerEventButton::Left);
        press("\n"); // Confirmation defaults to Cancel.
        assert!(discarded.borrow().is_empty());
        button("Discard pending send options").mock_single_click(PointerEventButton::Left);
        ui.set_channel_delivery(DeliveryState {
            attempt: "attempt-b".into(),
            busy: false,
        });
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(32));
        button("Discard pending send options").mock_single_click(PointerEventButton::Left);
        assert!(discarded.borrow().is_empty());
        button("Discard pending send").mock_single_click(PointerEventButton::Left);
        assert_eq!(discarded.borrow().as_slice(), ["attempt-b"]);
    }
    ui.hide().unwrap();
}
