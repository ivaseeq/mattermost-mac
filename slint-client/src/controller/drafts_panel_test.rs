use super::*;
use crate::controller::send_tests::{finish, request_with_headers};
use serde_json::{Value, json};
use std::sync::atomic::AtomicBool;
use tokio::{io::AsyncWriteExt, net::TcpListener};

const USER: &str = "viewer";
const FOREIGN_ATTEMPT: &str = "attempt-from-second-handle";

fn channel(id: &str) -> Value {
    let team = if id == "oldroom" {
        "oldteam"
    } else {
        "newteam"
    };
    json!({"id": id, "team_id": team, "name": id, "display_name": id, "type": "P"})
}

async fn fixture() -> (String, Arc<AtomicBool>, AbortHandle) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = format!("http://{}/", listener.local_addr().unwrap());
    let revoked = Arc::new(AtomicBool::new(false));
    let fixture = tokio::spawn({
        let revoked = revoked.clone();
        async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let (headers, _) = request_with_headers(&mut stream).await;
                let request = headers.lines().next().unwrap();
                assert!(request.starts_with("GET "));
                let path = request.split_whitespace().nth(1).unwrap();
                let mut status = "200 OK";
                let response = match path {
                    "/api/v4/users/me" => json!({"id": USER, "username": USER}),
                    "/api/v4/users/me/teams" => json!([
                        {"id": "oldteam", "name": "old", "display_name": "Old team"},
                        {"id": "newteam", "name": "new", "display_name": "New team"}
                    ]),
                    "/api/v4/users/me/channels" => {
                        json!([channel("oldroom"), channel("target"), channel("private")])
                    }
                    "/api/v4/users/me/teams/newteam/channels/members" => {
                        json!([{"channel_id": "target"}])
                    }
                    "/api/v4/users/viewer/teams/newteam/channels/categories" => {
                        json!({"categories": [{
                            "user_id": USER, "team_id": "newteam", "type": "favorites", "channel_ids": []
                        }]})
                    }
                    "/api/v4/channels/target/posts?per_page=60" => {
                        json!({"order": ["receipt"], "posts": {"receipt": {
                            "id": "receipt", "channel_id": "target", "root_id": "root",
                            "user_id": USER, "create_at": 2, "message": "submitted",
                            "props": {"postroom_pending_id": FOREIGN_ATTEMPT}
                        }}})
                    }
                    "/api/v4/channels/target/posts?per_page=60&collapsedThreads=true" => {
                        json!({"order": [], "posts": {}})
                    }
                    "/api/v4/posts/root/thread" => json!({"order": ["root"], "posts": {"root": {
                        "id": "root", "channel_id": "target", "user_id": USER,
                        "create_at": 1, "message": "root"
                    }}}),
                    "/api/v4/channels/target/members/viewer"
                        if !revoked.load(Ordering::Acquire) =>
                    {
                        json!({"user_id": USER, "channel_id": "target"})
                    }
                    "/api/v4/channels/oldroom/members/viewer" => {
                        json!({"user_id": USER, "channel_id": "oldroom"})
                    }
                    path if path.ends_with("/members/viewer") => {
                        status = "403 Forbidden";
                        json!({})
                    }
                    path if path.starts_with("/api/v4/channels/") => {
                        channel(path.rsplit('/').next().unwrap())
                    }
                    path if path.starts_with("/api/v4/posts/") => {
                        let id = path.rsplit('/').next().unwrap();
                        let room = match id {
                            "wrongroom" => "oldroom",
                            "old-root" => "oldroom",
                            "private-root" => "private",
                            _ => "target",
                        };
                        json!({
                            "id": id, "channel_id": room, "user_id": USER, "create_at": 1,
                            "message": if room == "private" { "private metadata" } else { id },
                        })
                    }
                    other => panic!("unexpected HTTP request {other}"),
                };
                let response = response.to_string();
                stream.write_all(format!(
                    "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{response}",
                    response.len()
                ).as_bytes()).await.unwrap();
            }
        }
    });
    (addr, revoked, fixture.abort_handle())
}

async fn controller(addr: &str, base: &std::path::Path) -> Controller {
    let store = || LocalState::open_at(base, addr, USER).unwrap();
    let mut controller = Controller {
        client: Some(Client::resume(addr, "synthetic-token").await.unwrap()),
        store: Some(store()),
        writer: Some(DraftWriter::start(store(), || {}).unwrap()),
        ..Controller::default()
    };
    controller.workspace.selection.team = "oldteam".into();
    controller.workspace.select_room(Some("oldroom".into()));
    controller.workspace.known_rooms.insert("oldroom".into());
    controller
}

fn action(controller: &mut Controller, action: Action) {
    controller.command(Command::DraftPanel(
        controller.epoch,
        controller.intent,
        action,
    ));
}

fn guard() -> PanelGuard {
    Arc::new(AtomicBool::new(true))
}

async fn show(controller: &mut Controller) {
    action(controller, Action::Show(guard()));
    finish(controller).await;
}

fn row_for(controller: &Controller, room: &str, root: Option<&str>) -> String {
    controller
        .draft_panel
        .destinations
        .iter()
        .find(|(_, key)| key.room == room && key.root.as_deref() == root)
        .unwrap()
        .0
        .clone()
}

fn prepare(controller: &mut Controller, room: &str, root: Option<&str>) -> String {
    let row = row_for(controller, room, root);
    action(controller, Action::Prepare(row, Box::new(|| true)));
    let id = controller.draft_panel().confirmation;
    assert!(!id.is_empty());
    id
}

fn pending_in_other_process(body: &str) -> PendingSend {
    PendingSend {
        pending_id: FOREIGN_ATTEMPT.into(),
        channel_id: "target".into(),
        root_id: Some("root".into()),
        body: body.into(),
        file_ids: Vec::new(),
    }
}

#[tokio::test]
async fn opening_a_refreshed_draft_exposes_the_attempt_from_a_second_handle() {
    let base = tempfile::tempdir().unwrap();
    let (addr, _, server) = fixture().await;
    let mut controller = controller(&addr, base.path()).await;
    controller.restore_attempts();
    let mut other = LocalState::open_at(base.path(), &addr, USER).unwrap();
    other
        .set_draft("target", Some("root"), "submitted")
        .unwrap();
    show(&mut controller).await;
    assert!(!controller.draft_panel().rows[0].pending);
    let attempt = pending_in_other_process("submitted");
    other.record_draft_send(&attempt).unwrap();
    other
        .set_draft("target", Some("root"), "newer text")
        .unwrap();
    action(&mut controller, Action::Refresh);
    finish(&mut controller).await;
    assert!(controller.draft_panel().rows[0].pending);

    let row = row_for(&controller, "target", Some("root"));
    action(&mut controller, Action::Open(row));
    finish(&mut controller).await;
    let view = controller.snapshot();
    assert_eq!(view.reply_draft.text, "newer text");
    assert_eq!(
        view.thread_delivery.attempt.as_str(),
        attempt.pending_id,
        "Open must expose the exact durable attempt for Check delivery"
    );
    assert!(!view.thread_delivery.busy);
    let key = controller.workspace.selection.destination(true).unwrap();
    controller.command(Command::CheckDelivery(
        controller.epoch,
        key,
        attempt.pending_id,
    ));
    while !controller.jobs.is_empty() {
        finish(&mut controller).await;
    }
    assert!(controller.snapshot().thread_delivery.attempt.is_empty());
    assert_eq!(controller.snapshot().reply_draft.text, "newer text");
    assert!(
        other
            .pending_send("target", Some("root"))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        other.try_draft("target", Some("root")).unwrap(),
        "newer text"
    );
    server.abort();
}

#[tokio::test]
async fn opening_a_draft_drops_a_restored_attempt_already_removed_by_a_second_handle() {
    let base = tempfile::tempdir().unwrap();
    let (addr, _, server) = fixture().await;
    let mut controller = controller(&addr, base.path()).await;
    let mut other = LocalState::open_at(base.path(), &addr, USER).unwrap();
    other
        .set_draft("target", Some("root"), "submitted")
        .unwrap();
    let attempt = pending_in_other_process("submitted");
    other.record_draft_send(&attempt).unwrap();
    controller.restore_attempts();
    show(&mut controller).await;
    assert!(controller.draft_panel().rows[0].pending);

    let row = row_for(&controller, "target", Some("root"));
    action(&mut controller, Action::Open(row));
    assert!(
        other
            .discard_send("target", Some("root"), &attempt.pending_id)
            .unwrap()
    );
    finish(&mut controller).await;
    let view = controller.snapshot();
    assert_eq!(view.reply_draft.text, "submitted");
    assert!(view.thread_delivery.attempt.is_empty());
    server.abort();
}

#[tokio::test]
async fn an_unrelated_post_change_does_not_cancel_refresh_open_or_discard() {
    let base = tempfile::tempdir().unwrap();
    let (addr, _, server) = fixture().await;
    let mut controller = controller(&addr, base.path()).await;
    let store = controller.store.as_mut().unwrap();
    store.set_draft("target", Some("root"), "to open").unwrap();
    store
        .set_draft("target", Some("sibling"), "to discard")
        .unwrap();
    show(&mut controller).await;

    action(&mut controller, Action::Refresh);
    controller.live_event(Some(LiveEvent::PostChanged(Some("unrelated".into()))));
    assert!(
        controller.draft_panel().busy,
        "unrelated post cancelled Refresh"
    );
    finish(&mut controller).await;

    let id = prepare(&mut controller, "target", Some("sibling"));
    action(&mut controller, Action::Confirm(id, guard()));
    controller.live_event(Some(LiveEvent::PostChanged(Some("unrelated".into()))));
    assert!(
        controller.draft_panel().busy,
        "unrelated post cancelled Discard"
    );
    finish(&mut controller).await;
    assert!(
        controller
            .store
            .as_ref()
            .unwrap()
            .try_draft("target", Some("sibling"))
            .unwrap()
            .is_empty()
    );

    let row = row_for(&controller, "target", Some("root"));
    action(&mut controller, Action::Open(row));
    controller.live_event(Some(LiveEvent::PostChanged(Some("unrelated".into()))));
    assert!(
        controller.draft_panel().busy,
        "unrelated post cancelled Open"
    );
    finish(&mut controller).await;
    assert_eq!(controller.workspace.selection.root.as_deref(), Some("root"));
    server.abort();
}

#[tokio::test]
async fn opening_does_not_replace_a_live_attempt_or_enable_another_post() {
    let base = tempfile::tempdir().unwrap();
    let (addr, _, server) = fixture().await;
    let mut controller = controller(&addr, base.path()).await;
    let mut other = LocalState::open_at(base.path(), &addr, USER).unwrap();
    other
        .set_draft("target", Some("root"), "submitted")
        .unwrap();
    let attempt = pending_in_other_process("submitted");
    other.record_draft_send(&attempt).unwrap();
    controller.restore_attempts();
    let key = Destination {
        room: "target".into(),
        root: Some("root".into()),
    };
    let local = controller.workspace.drafts.attempts.get_mut(&key).unwrap();
    local.draft.edit = 7;
    local.checking = true;
    show(&mut controller).await;

    let row = row_for(&controller, "target", Some("root"));
    action(&mut controller, Action::Open(row));
    assert!(
        other
            .discard_send("target", Some("root"), &attempt.pending_id)
            .unwrap()
    );
    finish(&mut controller).await;
    let local = &controller.workspace.drafts.attempts[&key];
    assert_eq!(local.id, attempt.pending_id);
    assert_eq!(local.draft.edit, 7);
    assert!(controller.snapshot().thread_delivery.busy);
    server.abort();
}

#[tokio::test]
async fn post_change_removes_affected_thread_labels_but_only_cancels_affected_jobs() {
    let base = tempfile::tempdir().unwrap();
    let (addr, _, server) = fixture().await;
    let mut controller = controller(&addr, base.path()).await;
    controller.workspace.select_room(None);
    let store = controller.store.as_mut().unwrap();
    store
        .set_draft("oldroom", Some("old-root"), "thread label")
        .unwrap();
    store.set_draft("oldroom", None, "channel draft").unwrap();
    store.set_draft("target", Some("root"), "target").unwrap();
    show(&mut controller).await;

    let id = prepare(&mut controller, "target", Some("root"));
    action(&mut controller, Action::Confirm(id, guard()));
    controller.live_event(Some(LiveEvent::PostChanged(Some("oldroom".into()))));
    assert!(controller.draft_panel().busy);
    assert_eq!(controller.draft_panel().rows.len(), 2);
    assert!(
        !controller
            .draft_panel()
            .rows
            .iter()
            .any(|row| row.detail == "Thread · old-root")
    );
    finish(&mut controller).await;
    assert_eq!(controller.draft_panel().rows.len(), 1);
    assert_eq!(controller.draft_panel().rows[0].detail, "Channel draft");

    action(&mut controller, Action::Refresh);
    controller.live_event(Some(LiveEvent::PostChanged(Some("oldroom".into()))));
    assert!(!controller.draft_panel().visible);
    assert!(controller.draft_panel().rows.is_empty());
    server.abort();
}

#[tokio::test]
async fn lists_verified_addresses_and_opens_the_exact_cross_team_thread() {
    let base = tempfile::tempdir().unwrap();
    let (addr, _, server) = fixture().await;
    let mut controller = controller(&addr, base.path()).await;
    // A stale directory still includes a different, denied room. The
    // verified draft route only authorizes opening its exact destination.
    Arc::make_mut(&mut controller.denied).insert("private".into(), "newteam".into());
    let store = controller.store.as_mut().unwrap();
    store
        .set_draft("target", Some("root"), "thread editor text")
        .unwrap();
    store
        .set_draft("oldroom", None, "own neighbouring draft")
        .unwrap();
    store
        .set_draft("private", Some("private-root"), "private draft")
        .unwrap();
    store
        .set_draft("target", Some("wrongroom"), "invalid association")
        .unwrap();
    show(&mut controller).await;
    let panel = controller.draft_panel();
    assert_eq!(panel.rows.len(), 2);
    assert!(
        panel
            .rows
            .iter()
            .any(|row| row.title == "New team · target" && row.detail == "Thread · root")
    );
    assert!(!format!("{panel:?}").contains("thread editor text"));
    assert!(!format!("{panel:?}").contains("private metadata"));
    let row = row_for(&controller, "target", Some("root"));
    action(&mut controller, Action::Open(row));
    finish(&mut controller).await;
    assert_eq!(controller.workspace.selection.team, "newteam");
    assert_eq!(
        controller.workspace.selection.room.as_deref(),
        Some("target")
    );
    assert_eq!(controller.workspace.selection.root.as_deref(), Some("root"));
    assert_eq!(controller.snapshot().reply_draft.text, "thread editor text");
    assert!(controller.denied.contains_key("private"));
    assert!(
        !controller
            .workspace
            .rooms
            .iter()
            .any(|room| room.id == "private")
    );
    assert!(!controller.workspace.known_rooms.contains("private"));
    assert!(!controller.draft_panel().visible);
    server.abort();
}

#[tokio::test]
async fn discard_fences_cancel_navigation_and_new_edits_and_updates_only_the_target() {
    let base = tempfile::tempdir().unwrap();
    let (addr, _, server) = fixture().await;
    let mut controller = controller(&addr, base.path()).await;
    let store = controller.store.as_mut().unwrap();
    store.set_draft("oldroom", None, "original").unwrap();
    store
        .set_draft_file_ids("oldroom", None, &[], &["localfile".into()])
        .unwrap();
    store
        .set_draft("target", Some("root"), "neighbour")
        .unwrap();
    let key = controller.workspace.selection.destination(false).unwrap();
    controller.ensure_draft(&key);
    show(&mut controller).await;

    let cancelled = prepare(&mut controller, "oldroom", None);
    let cancel = guard();
    action(&mut controller, Action::Confirm(cancelled, cancel.clone()));
    cancel.store(false, Ordering::Release);
    finish(&mut controller).await;
    assert_eq!(controller.snapshot().draft.text, "original");

    let stale = prepare(&mut controller, "oldroom", None);
    let epoch = controller.epoch;
    controller.command(Command::Edit(
        epoch,
        key,
        Draft {
            text: "newer".into(),
            edit: 1,
        },
    ));
    action(&mut controller, Action::Confirm(stale, guard()));
    finish(&mut controller).await;
    assert_eq!(controller.snapshot().draft.text, "newer");

    let stale_navigation = prepare(&mut controller, "oldroom", None);
    action(&mut controller, Action::Confirm(stale_navigation, guard()));
    let intent = controller.navigation.fetch_add(1, Ordering::AcqRel) + 1;
    finish(&mut controller).await;
    assert_eq!(controller.snapshot().draft.text, "newer");
    assert!(!controller.draft_panel().visible);
    assert!(controller.accept_navigation(epoch, intent));

    show(&mut controller).await;
    let confirmed = prepare(&mut controller, "oldroom", None);
    action(&mut controller, Action::Confirm(confirmed, guard()));
    finish(&mut controller).await;
    assert!(controller.snapshot().draft.text.is_empty());
    assert_eq!(controller.snapshot().draft.edit, 1);
    let store = controller.store.as_ref().unwrap();
    assert!(store.try_draft("oldroom", None).unwrap().is_empty());
    assert!(store.draft_file_ids("oldroom", None).unwrap().is_empty());
    assert!(controller.snapshot().draft_files.is_empty());
    assert_eq!(
        store.try_draft("target", Some("root")).unwrap(),
        "neighbour"
    );
    assert_eq!(controller.draft_panel().rows.len(), 1);
    server.abort();
}

#[tokio::test]
async fn discard_rechecks_membership_and_leaves_unconfirmed_delivery_intact() {
    let base = tempfile::tempdir().unwrap();
    let (addr, revoked, server) = fixture().await;
    let mut controller = controller(&addr, base.path()).await;
    controller
        .store
        .as_mut()
        .unwrap()
        .set_draft("target", Some("root"), "saved")
        .unwrap();
    show(&mut controller).await;
    let confirmation = prepare(&mut controller, "target", Some("root"));
    revoked.store(true, Ordering::Release);
    action(&mut controller, Action::Confirm(confirmation, guard()));
    finish(&mut controller).await;
    assert!(controller.draft_panel().rows.is_empty());
    assert_eq!(
        controller
            .store
            .as_ref()
            .unwrap()
            .try_draft("target", Some("root"))
            .unwrap(),
        "saved"
    );

    revoked.store(false, Ordering::Release);
    action(&mut controller, Action::Refresh);
    finish(&mut controller).await;
    let confirmation = prepare(&mut controller, "target", Some("root"));
    controller
        .store
        .as_mut()
        .unwrap()
        .record_draft_send(&PendingSend {
            pending_id: "uncertain".into(),
            channel_id: "target".into(),
            root_id: Some("root".into()),
            body: "saved".into(),
            file_ids: vec![],
        })
        .unwrap();
    action(&mut controller, Action::Confirm(confirmation, guard()));
    finish(&mut controller).await;
    assert_eq!(
        controller
            .store
            .as_ref()
            .unwrap()
            .pending_sends()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        controller
            .store
            .as_ref()
            .unwrap()
            .try_draft("target", Some("root"))
            .unwrap(),
        "saved"
    );
    server.abort();
}
