use super::*;
use crate::controller::send_tests::{finish, request_with_headers};
use serde_json::{Value, json};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
    time::timeout,
};

const ROOM: &str = "fixture-room";
const ROOT: &str = "fixture-root";
const USER: &str = "fixture-user";

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered upload controls"]
fn compact_cancel_upload_is_accessible_and_targets_only_its_editor() {
    use crate::{Postroom, Ui, UploadProgress, wire_callbacks};
    use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
    use slint::ComponentHandle;

    assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
    i_slint_backend_testing::init_no_event_loop();
    let ui = Postroom::new().unwrap();
    ui.window().set_size(slint::PhysicalSize::new(640, 500));
    ui.set_signed_in(true);
    ui.set_selected_room(ROOM.into());
    ui.set_draft("channel draft".into());
    ui.set_reply_draft("reply draft".into());
    ui.show().unwrap();
    let mut view = Snapshot {
        signed_in: true,
        epoch: 9,
        ..Snapshot::default()
    };
    view.selection.room(Some(ROOM.into()));
    let state = Ui::default();
    let (send, mut commands) = mpsc::unbounded_channel();
    wire_callbacks(
        &ui,
        &state,
        &send,
        &Navigation::default(),
        &Visibility::default(),
    );
    for (reply, label, id) in [
        (false, "Cancel channel upload", 11),
        (true, "Cancel reply upload", 22),
    ] {
        view.selection.thread(reply.then(|| ROOT.to_owned()));
        state.lock().unwrap().view = Arc::new(view.clone());
        let progress = UploadProgress {
            batch: id.to_string().into(),
            filename: format!("{}.png", "very long attachment name ".repeat(16)).into(),
            position: 2,
            total: 3,
        };
        if reply {
            ui.set_draft_upload(Default::default());
            ui.set_draft_uploading(false);
            ui.set_thread_root(ROOT.into());
            ui.set_reply_uploading(true);
            ui.set_reply_upload(progress);
        } else {
            ui.set_draft_uploading(true);
            ui.set_draft_upload(progress);
        }
        mock_elapsed_time(Duration::from_millis(32));
        let action = ElementHandle::find_by_accessible_label(&ui, label)
            .find(|item| item.accessible_role() == Some(AccessibleRole::Button))
            .unwrap_or_else(|| panic!("Missing {label}"));
        assert!(action.absolute_position().x + action.size().width <= 640.0);
        action.invoke_accessible_default_action();
        let Ok(Command::CancelUpload(scope, batch)) = commands.try_recv() else {
            panic!("the accessible cancel action did not dispatch");
        };
        assert_eq!(batch, id);
        assert_eq!(scope.epoch, 9);
        assert_eq!(scope.key, view.selection.destination(reply).unwrap());
        assert!(commands.try_recv().is_err());
        if reply {
            ui.set_reply_uploading(false);
            ui.set_reply_upload(Default::default());
        } else {
            ui.set_draft_uploading(false);
            ui.set_draft_upload(Default::default());
        }
        let notices = || ElementHandle::find_by_accessible_label(&ui, "Upload stopped").count();
        mock_elapsed_time(Duration::from_millis(32));
        assert_eq!(notices(), 0, "do not announce an unconfirmed cancellation");
        ui.set_cancelled_upload(id.to_string().into());
        mock_elapsed_time(Duration::from_millis(32));
        assert_eq!(notices(), 1);
        // Let the reactive timer start and verify it does not immediately
        // clear the live region before advancing beyond the three seconds.
        for _ in 0..10 {
            mock_elapsed_time(Duration::from_millis(100));
        }
        assert_eq!(notices(), 1);
        for _ in 0..22 {
            mock_elapsed_time(Duration::from_millis(100));
        }
        assert_eq!(notices(), 0);
    }
    assert_eq!(ui.get_draft(), "channel draft");
    assert_eq!(ui.get_reply_draft(), "reply draft");
}

async fn reply_json(mut stream: TcpStream, payload: Value) -> std::io::Result<()> {
    let payload = payload.to_string();
    stream.write_all(format!(
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
        payload.len()
    ).as_bytes()).await
}

async fn get(server: &TcpListener, path: &str, payload: Value) {
    let (mut stream, _) = server.accept().await.unwrap();
    let (headers, _) = request_with_headers(&mut stream).await;
    assert_eq!(
        headers.lines().next().unwrap(),
        format!("GET {path} HTTP/1.1")
    );
    reply_json(stream, payload).await.unwrap();
}

fn file(id: &str) -> FileInfo {
    FileInfo {
        id: id.into(),
        name: id.into(),
        size: None,
        mime_type: None,
    }
}

#[tokio::test]
async fn cancellation_preserves_acknowledged_files_and_fences_the_next_batch() {
    for reply in [false, true] {
        timeout(Duration::from_secs(8), exercise_cancellation(reply))
            .await
            .expect("loopback upload barriers should complete");
    }
}

async fn exercise_cancellation(reply: bool) {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = format!("http://{}/", server.local_addr().unwrap());
    let (seen, mut posted) = mpsc::unbounded_channel();
    let (acknowledge, mut acks) = mpsc::channel(1);
    let fixture = tokio::spawn(async move {
        get(
            &server,
            "/api/v4/users/me",
            json!({"id": USER, "username": USER}),
        )
        .await;
        for (name, id) in [
            ("first.txt", "first"),
            ("second.txt", "late"),
            ("retry.txt", "retry"),
        ] {
            if reply {
                get(&server, "/api/v4/posts/fixture-root/thread", json!({
                    "order": [ROOT], "posts": { (ROOT): {
                        "id": ROOT, "channel_id": ROOM, "user_id": USER, "message": "", "create_at": 1
                    }}
                })).await;
            }
            get(
                &server,
                "/api/v4/channels/fixture-room/members/fixture-user",
                json!({"channel_id": ROOM, "user_id": USER}),
            )
            .await;
            let (mut stream, _) = server.accept().await.unwrap();
            let (headers, body) = request_with_headers(&mut stream).await;
            assert_eq!(
                headers.lines().next().unwrap(),
                format!("POST /api/v4/files?channel_id={ROOM}&filename={name} HTTP/1.1")
            );
            assert_eq!(body, name);
            seen.send(name).unwrap();
            assert_eq!(acks.recv().await, Some(name));
            let result =
                reply_json(stream, json!({"file_infos": [{"id": id, "name": name}]})).await;
            if name != "second.txt" {
                result.unwrap();
            }
        }
        assert!(
            timeout(Duration::from_millis(100), server.accept())
                .await
                .is_err()
        );
    });

    let temp = tempfile::tempdir().unwrap();
    let open = || LocalState::open_at(temp.path(), &addr, USER).unwrap();
    let mut store = open();
    store.set_draft(ROOM, None, "channel text").unwrap();
    store.set_draft(ROOM, Some(ROOT), "reply text").unwrap();
    let mut controller = Controller {
        client: Some(Client::resume(&addr, "synthetic").await.unwrap()),
        store: Some(store),
        ..Controller::default()
    };
    controller.workspace.selection.room(Some(ROOM.into()));
    controller.workspace.selection.thread(Some(ROOT.into()));
    controller.workspace.known_rooms.insert(ROOM.into());
    controller.ensure_editors();
    let selection = controller.workspace.selection.clone();
    let target = selection.destination(reply).unwrap();
    let neighbour = selection.destination(!reply).unwrap();
    controller.save_uploaded_attachment(&neighbour, file("neighbour"));
    let paths = |names: &[&str]| {
        names
            .iter()
            .map(|name| {
                let path = temp.path().join(name);
                std::fs::write(&path, name).unwrap();
                path
            })
            .collect::<Vec<_>>()
    };
    let scope = |controller: &Controller, reply| {
        AttachmentScope::capture(&controller.snapshot(), controller.intent, reply).unwrap()
    };
    let progress = |controller: &Controller| {
        let view = controller.snapshot();
        let (active, other) = if reply {
            (view.reply_upload, view.draft_upload)
        } else {
            (view.draft_upload, view.reply_upload)
        };
        assert!(other.is_none());
        active
    };
    controller.command(Command::PickAttachments(
        scope(&controller, reply),
        paths(&["first.txt", "second.txt", "skipped.txt"]).into(),
    ));
    let first = progress(&controller).unwrap();
    assert_eq!(
        (first.name.as_str(), first.position, first.total),
        ("first.txt", 1, 3)
    );
    assert_eq!(posted.recv().await, Some("first.txt"));
    assert!(controller.attachment_ids(&target).is_empty());
    assert_eq!(progress(&controller), Some(first.clone()));
    acknowledge.send("first.txt").await.unwrap();
    finish(&mut controller).await;

    assert_eq!(posted.recv().await, Some("second.txt"));
    assert_eq!(
        progress(&controller),
        Some(UploadStatus {
            batch: first.batch,
            name: "second.txt".into(),
            position: 2,
            total: 3,
        })
    );
    assert_eq!(controller.attachment_ids(&target), ["first"]);
    controller.command(Command::CancelUpload(
        scope(&controller, !reply),
        first.batch,
    ));
    assert!(progress(&controller).is_some());
    let mut previous_account = scope(&controller, reply);
    previous_account.epoch = previous_account.epoch.wrapping_add(1);
    controller.command(Command::CancelUpload(previous_account, first.batch));
    let mut other_server = scope(&controller, reply);
    other_server.server.push_str("other/");
    controller.command(Command::CancelUpload(other_server, first.batch));
    assert_eq!(progress(&controller).unwrap().batch, first.batch);
    let stop = scope(&controller, reply);
    // The click is already queued. A revocation for a different room cannot
    // authorize another file in this batch to start after the user stopped it.
    controller.workspace.known_rooms.insert("elsewhere".into());
    controller.live_event(Some(mm_client::LiveEvent::MembershipChanged(Some(
        "elsewhere".into(),
    ))));
    assert_ne!(stop.membership, controller.membership_revision);
    assert_eq!(progress(&controller).unwrap().batch, first.batch);
    controller.command(Command::CancelUpload(stop, first.batch));
    assert!(progress(&controller).is_none());
    assert!(matches!(controller.jobs.join_next().await, Some(Err(error)) if error.is_cancelled()));
    acknowledge.send("second.txt").await.unwrap();
    assert_eq!(controller.snapshot().cancelled_upload, Some(first.batch));
    assert!(controller.snapshot().error.is_empty());
    assert_eq!(controller.workspace.selection, selection);

    controller.command(Command::PickAttachments(
        scope(&controller, reply),
        paths(&["retry.txt"]).into(),
    ));
    let next = progress(&controller).unwrap();
    assert_ne!(next.batch, first.batch);
    assert_eq!((next.position, next.total), (1, 1));
    controller.command(Command::CancelUpload(
        scope(&controller, reply),
        first.batch,
    ));
    // Also model an old successful response already dequeued before abort.
    controller.complete(Job::Upload(
        controller.epoch,
        first.batch,
        "second.txt".into(),
        Ok(file("late")),
    ));
    assert_eq!(progress(&controller), Some(next));
    assert_eq!(posted.recv().await, Some("retry.txt"));
    acknowledge.send("retry.txt").await.unwrap();
    finish(&mut controller).await;
    fixture.await.unwrap();

    assert!(progress(&controller).is_none());
    assert_eq!(controller.attachment_ids(&target), ["first", "retry"]);
    assert_eq!(controller.attachment_ids(&neighbour), ["neighbour"]);
    assert_eq!(
        open().draft_file_ids(ROOM, target.root.as_deref()).unwrap(),
        ["first", "retry"]
    );
    assert_eq!(
        open()
            .draft_file_ids(ROOM, neighbour.root.as_deref())
            .unwrap(),
        ["neighbour"]
    );
    let view = controller.snapshot();
    assert_eq!(view.draft.text, "channel text");
    assert_eq!(view.reply_draft.text, "reply text");
    assert_eq!(view.selection, selection);
}
