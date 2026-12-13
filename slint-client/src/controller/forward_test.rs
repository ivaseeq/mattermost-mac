use super::*;
use crate::controller::send_tests::{finish, request_with_headers};
use serde_json::{Value, json};
use tokio::{io::AsyncWriteExt, net::TcpListener, time::timeout};

const USER: &str = "viewer";
const REPLY: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaa";
const ROOT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbb";
const SOURCE: &str = "source";
const TARGET: &str = "target";

#[derive(Clone, Copy, Debug, Default)]
enum Fault {
    #[default]
    None,
    Private,
    WrongTeam,
    SourceDenied,
    SourceMissing,
    ChannelMetadataMissing,
    PostMissing,
    TargetDenied,
    WrongMemberUser,
    MissingMemberChannel,
    TeamDenied,
    WrongPost,
    EditedPost,
}

struct Fixture {
    url: String,
    fault: Arc<Mutex<Fault>>,
    requests: Arc<Mutex<Vec<String>>>,
    sent: mpsc::UnboundedReceiver<Value>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn channel(id: &str, team: &str, kind: &str) -> Value {
    json!({"id": id, "team_id": team, "type": kind, "name": id,
           "display_name": "Same display name", "delete_at": 0})
}

fn cached_reply() -> Post {
    Post {
        id: REPLY.into(),
        channel_id: SOURCE.into(),
        root_id: ROOT.into(),
        user_id: USER.into(),
        author: "Author".into(),
        body: "Source text must never be forwarded".into(),
        created_at: 1,
        edited_at: 0,
        pinned: false,
        system: false,
        reply_count: 0,
        pending_id: String::new(),
        files: vec![FileInfo {
            id: "source-attachment".into(),
            name: "never-forward.txt".into(),
            size: None,
            mime_type: None,
        }],
        reactions: vec![],
    }
}

async fn fixture() -> Fixture {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/prefix", listener.local_addr().unwrap());
    let fault = Arc::new(Mutex::new(Fault::None));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let (sent_tx, sent) = mpsc::unbounded_channel();
    let task = tokio::spawn({
        let (fault, requests) = (fault.clone(), requests.clone());
        async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let (headers, body) = request_with_headers(&mut stream).await;
                let mut request = headers.split_whitespace();
                let method = request.next().unwrap();
                let path = request
                    .next()
                    .unwrap()
                    .strip_prefix("/prefix/api/v4")
                    .unwrap();
                requests.lock().unwrap().push(path.into());
                let fault = *fault.lock().unwrap();
                let mut status = "200 OK";
                let response = match (method, path) {
                    ("GET", "/users/me") => json!({"id": USER, "username": USER}),
                    ("GET", "/channels/source")
                        if matches!(fault, Fault::ChannelMetadataMissing) =>
                    {
                        status = "404 Not Found";
                        json!({})
                    }
                    ("GET", "/channels/source") => channel(
                        SOURCE,
                        "alpha",
                        if matches!(fault, Fault::Private) {
                            "P"
                        } else {
                            "O"
                        },
                    ),
                    ("GET", "/channels/target") => channel(
                        TARGET,
                        if matches!(fault, Fault::WrongTeam) {
                            "beta"
                        } else {
                            "alpha"
                        },
                        "O",
                    ),
                    ("GET", "/users/viewer/teams/alpha/channels") => json!([
                        channel(SOURCE, "alpha", "O"),
                        channel(TARGET, "alpha", "O"),
                        channel("same-label", "alpha", "O"),
                        channel("private", "alpha", "P"),
                        channel("other-team", "beta", "O"),
                        channel("dm", "", "D")
                    ]),
                    ("GET", "/teams/alpha/members/viewer")
                        if matches!(fault, Fault::TeamDenied) =>
                    {
                        status = "404 Not Found";
                        json!({})
                    }
                    ("GET", "/teams/alpha/members/viewer") => {
                        json!({"team_id": "alpha", "user_id": USER, "delete_at": 0})
                    }
                    ("GET", "/channels/source/members/viewer") => match fault {
                        Fault::SourceDenied => {
                            status = "403 Forbidden";
                            json!({})
                        }
                        Fault::SourceMissing => {
                            status = "404 Not Found";
                            json!({})
                        }
                        _ => json!({"channel_id": SOURCE, "user_id": USER}),
                    },
                    ("GET", "/channels/target/members/viewer") => match fault {
                        Fault::TargetDenied => {
                            status = "404 Not Found";
                            json!({})
                        }
                        Fault::WrongMemberUser => json!({"channel_id": TARGET, "user_id": "other"}),
                        Fault::MissingMemberChannel => json!({"user_id": USER}),
                        _ => json!({"channel_id": TARGET, "user_id": USER}),
                    },
                    ("GET", path)
                        if path == format!("/posts/{REPLY}")
                            && matches!(fault, Fault::PostMissing) =>
                    {
                        status = "404 Not Found";
                        json!({})
                    }
                    ("GET", path) if path == format!("/posts/{REPLY}") => json!({
                        "id": if matches!(fault, Fault::WrongPost) { ROOT } else { REPLY },
                        "channel_id": SOURCE, "root_id": ROOT, "user_id": USER, "create_at": 1,
                        "edit_at": if matches!(fault, Fault::EditedPost) { 2 } else { 0 },
                        "delete_at": 0, "message": cached_reply().body
                    }),
                    ("GET", path)
                        if path.starts_with("/channels/target/posts?")
                            || path.starts_with("/channels/same-label/posts?") =>
                    {
                        json!({"posts": {}, "order": []})
                    }
                    ("POST", "/posts") => {
                        let payload: Value = serde_json::from_str(&body).unwrap();
                        sent_tx.send(payload.clone()).unwrap();
                        json!({
                            "id": ROOT, "channel_id": payload["channel_id"], "root_id": payload["root_id"],
                            "user_id": USER, "create_at": 3, "message": payload["message"],
                            "props": payload["props"], "pending_post_id": payload["pending_post_id"]
                        })
                    }
                    other => panic!("unexpected fixture request {other:?}"),
                };
                let response = response.to_string();
                let data = format!(
                    "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{response}",
                    response.len()
                );
                // A superseded check may close the socket before its response.
                let _ = stream.write_all(data.as_bytes()).await;
            }
        }
    });
    Fixture {
        url,
        fault,
        requests,
        sent,
        task,
    }
}

async fn controller(fixture: &Fixture, base: &std::path::Path) -> Controller {
    let store = || LocalState::open_at(base, &fixture.url, USER).unwrap();
    let mut ctrl = Controller {
        client: Some(
            Client::resume(&fixture.url, "synthetic-token")
                .await
                .unwrap(),
        ),
        store: Some(store()),
        writer: Some(DraftWriter::start(store(), || {}).unwrap()),
        live_online: true,
        ..Controller::default()
    };
    let directory = super::super::tests::directory_fixture(
        "alpha",
        &[SOURCE, "same-label", TARGET, "other-team", "private", "dm"],
    );
    ctrl.workspace.teams = directory.teams;
    ctrl.workspace.replace_rooms(directory.rooms);
    ctrl.workspace.selection.team = directory.selected;
    ctrl.workspace.select_room(Some(SOURCE.into()));
    ctrl.workspace.select_thread(Some(ROOT.into()));
    ctrl.workspace.replies = vec![cached_reply()];
    ctrl
}

fn begin(ctrl: &mut Controller) -> Arc<Gate> {
    let gate = Arc::new(Gate::default());
    let origin = Origin {
        source: Source::Reply,
        id: REPLY.into(),
        epoch: ctrl.epoch,
        intent: ctrl.intent,
        membership: ctrl.membership_revision,
        selection: ctrl.workspace.selection.clone(),
    };
    ctrl.command(Command::Forward(Action::Open(1, origin, gate.clone())));
    gate
}

fn confirm(ctrl: &mut Controller, room: &str) {
    ctrl.command(Command::Forward(Action::Confirm(1, room.into())));
}

#[tokio::test]
async fn forward_prepares_only_the_exact_reply_link_then_uses_the_explicit_channel_outbox() {
    let mut fixture = fixture().await;
    let base = tempfile::tempdir().unwrap();
    let mut ctrl = controller(&fixture, base.path()).await;
    let source = ctrl.workspace.selection.destination(false).unwrap();
    let reply = ctrl.workspace.selection.destination(true).unwrap();
    for (key, text, id) in [
        (&source, "channel draft", "channelfile"),
        (&reply, "thread draft", "threadfile"),
    ] {
        ctrl.store
            .as_mut()
            .unwrap()
            .set_draft(&key.room, key.root.as_deref(), text)
            .unwrap();
        ctrl.store
            .as_mut()
            .unwrap()
            .set_draft_file_ids(&key.room, key.root.as_deref(), &[], &[id.into()])
            .unwrap();
        ctrl.workspace.drafts.edit(
            key,
            Draft {
                text: text.into(),
                edit: 4,
            },
        );
    }

    begin(&mut ctrl);
    finish(&mut ctrl).await;
    let panel = ctrl.forward_panel();
    let handles: Vec<_> = panel
        .targets
        .iter()
        .map(|row| row.handle.as_str())
        .collect();
    assert_eq!(handles, ["same-label", TARGET]);
    assert_eq!(panel.targets[0].name, panel.targets[1].name);
    confirm(&mut ctrl, "private");
    assert!(ctrl.jobs.is_empty());
    confirm(&mut ctrl, TARGET);
    finish(&mut ctrl).await;

    let target = ctrl.workspace.selection.destination(false).unwrap();
    assert_eq!(target.room, TARGET);
    assert_eq!(ctrl.workspace.selection.root, None);
    let expected = format!("<{}/_redirect/pl/{REPLY}>\n\n", fixture.url);
    assert_eq!(ctrl.workspace.drafts.entries[&target].text, expected);
    assert!(ctrl.workspace.drafts.attempts.is_empty());
    assert!(fixture.sent.try_recv().is_err());
    for (key, text, id) in [
        (&source, "channel draft", "channelfile"),
        (&reply, "thread draft", "threadfile"),
    ] {
        let store = ctrl.store.as_ref().unwrap();
        assert_eq!(store.draft(&key.room, key.root.as_deref()), text);
        assert_eq!(
            store
                .draft_file_ids(&key.room, key.root.as_deref())
                .unwrap(),
            [id]
        );
        assert_eq!(ctrl.workspace.drafts.entries[key].text, text);
    }

    let mut draft = ctrl.workspace.drafts.entries[&target].clone();
    draft.text.push_str("My comment");
    draft.edit += 1;
    ctrl.command(Command::Send(
        ctrl.epoch,
        target.clone(),
        draft.clone(),
        vec![],
    ));
    let pending = ctrl
        .store
        .as_ref()
        .unwrap()
        .pending_send(TARGET, None)
        .unwrap()
        .unwrap();
    let sent = timeout(Duration::from_secs(3), fixture.sent.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sent["channel_id"], TARGET);
    assert_eq!(sent["root_id"], "");
    assert_eq!(sent["message"], draft.text);
    assert!(sent.get("file_ids").is_none());
    assert_eq!(sent["pending_post_id"], pending.pending_id);
}

#[tokio::test]
async fn forward_fresh_checks_fail_closed_and_never_read_unconfirmed_sources() {
    for fault in [
        Fault::Private,
        Fault::WrongTeam,
        Fault::SourceDenied,
        Fault::SourceMissing,
        Fault::TargetDenied,
        Fault::ChannelMetadataMissing,
        Fault::PostMissing,
        Fault::WrongMemberUser,
        Fault::MissingMemberChannel,
        Fault::TeamDenied,
        Fault::WrongPost,
        Fault::EditedPost,
    ] {
        let mut fixture = fixture().await;
        let base = tempfile::tempdir().unwrap();
        let mut ctrl = controller(&fixture, base.path()).await;
        begin(&mut ctrl);
        finish(&mut ctrl).await;
        *fixture.fault.lock().unwrap() = fault;
        confirm(&mut ctrl, TARGET);
        finish(&mut ctrl).await;
        assert_ne!(
            ctrl.workspace.selection.room.as_deref(),
            Some(TARGET),
            "{fault:?}"
        );
        assert_eq!(
            ctrl.denied.contains_key(SOURCE),
            matches!(fault, Fault::SourceDenied | Fault::SourceMissing),
            "{fault:?}",
        );
        assert_eq!(
            ctrl.denied.contains_key(TARGET),
            matches!(fault, Fault::TargetDenied),
            "{fault:?}",
        );
        assert!(!ctrl.denied.contains_key("same-label"));
        if matches!(fault, Fault::SourceDenied | Fault::SourceMissing) {
            // Revocation selects the next authorized row. It has the same
            // display label as the intended target but must stay untouched.
            assert!(ctrl.denied.contains_key(SOURCE));
            assert_eq!(ctrl.workspace.selection.room.as_deref(), Some("same-label"));
            assert!(
                ctrl.workspace
                    .drafts
                    .entries
                    .values()
                    .all(|draft| draft.text.is_empty())
            );
        }
        assert!(
            ctrl.store
                .as_ref()
                .unwrap()
                .draft_with_pending_send(TARGET, None)
                .unwrap()
                .0
                .is_empty()
        );
        assert!(!ctrl.workspace.drafts.entries.contains_key(&Destination {
            room: TARGET.into(),
            root: None
        }));
        assert!(fixture.sent.try_recv().is_err(), "{fault:?}");
        let requests = fixture.requests.lock().unwrap();
        let post_read = requests
            .iter()
            .any(|path| path == &format!("/posts/{REPLY}"));
        assert_eq!(
            post_read,
            matches!(
                fault,
                Fault::WrongPost | Fault::EditedPost | Fault::PostMissing
            ),
            "{fault:?}"
        );
    }
}

#[tokio::test]
async fn forward_preserves_the_destinations_draft_files_and_durable_pending_attempt() {
    for occupied in ["live text", "disk text", "disk files", "disk outbox"] {
        let mut fixture = fixture().await;
        let base = tempfile::tempdir().unwrap();
        let mut ctrl = controller(&fixture, base.path()).await;
        let target = Destination {
            room: TARGET.into(),
            root: None,
        };
        let store = ctrl.store.as_mut().unwrap();
        match occupied {
            "live text" => {
                ctrl.workspace.drafts.edit(
                    &target,
                    Draft {
                        text: occupied.into(),
                        edit: 6,
                    },
                );
            }
            "disk text" => store.set_draft(TARGET, None, occupied).unwrap(),
            "disk files" => store
                .set_draft_file_ids(TARGET, None, &[], &["diskfile".into()])
                .unwrap(),
            "disk outbox" => store
                .record_send(&PendingSend {
                    pending_id: "fixture-pending".into(),
                    channel_id: TARGET.into(),
                    root_id: None,
                    body: occupied.into(),
                    file_ids: vec![],
                })
                .unwrap(),
            _ => unreachable!(),
        }
        let initial = store.draft_with_pending_send(TARGET, None).unwrap();
        let initial_draft = ctrl.workspace.drafts.entries.get(&target).cloned();
        begin(&mut ctrl);
        finish(&mut ctrl).await;
        confirm(&mut ctrl, TARGET);
        finish(&mut ctrl).await;

        assert_eq!(ctrl.forward_panel().issue, Some(Issue::Occupied));
        assert_eq!(ctrl.workspace.selection.room.as_deref(), Some(SOURCE));
        assert_eq!(
            ctrl.workspace.drafts.entries.get(&target),
            initial_draft.as_ref()
        );
        assert_eq!(
            ctrl.store
                .as_ref()
                .unwrap()
                .draft_with_pending_send(TARGET, None)
                .unwrap(),
            initial
        );
        assert!(fixture.sent.try_recv().is_err());
    }
}

#[tokio::test]
async fn forward_late_success_cannot_survive_cancel_navigation_edit_revocation_or_epoch_change() {
    for invalidate in ["cancel", "navigate", "edit", "revoke", "epoch"] {
        let mut fixture = fixture().await;
        let base = tempfile::tempdir().unwrap();
        let mut ctrl = controller(&fixture, base.path()).await;
        let gate = begin(&mut ctrl);
        finish(&mut ctrl).await;
        confirm(&mut ctrl, TARGET);
        let already_received = timeout(Duration::from_secs(3), ctrl.jobs.join_next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(
            &already_received,
            Job::Forward(Completion::Link(_, _, Ok(_)))
        ));
        match invalidate {
            "cancel" => gate.cancel(),
            "navigate" => ctrl.navigation.store(1, Ordering::Release),
            "edit" => ctrl.workspace.replies[0].edited_at += 1,
            "revoke" => ctrl.revoke_room(TARGET),
            "epoch" => ctrl.epoch += 1,
            _ => unreachable!(),
        }
        ctrl.complete(already_received);
        assert_eq!(
            ctrl.workspace.selection.room.as_deref(),
            Some(SOURCE),
            "{invalidate}"
        );
        assert_eq!(ctrl.workspace.selection.root.as_deref(), Some(ROOT));
        assert!(!ctrl.workspace.drafts.entries.contains_key(&Destination {
            room: TARGET.into(),
            root: None
        }));
        assert!(fixture.sent.try_recv().is_err());
    }
}

async fn hold_completed_membership_loss(ctrl: &mut Controller, room: &str) -> Job {
    let job = timeout(Duration::from_secs(3), ctrl.jobs.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(
        &job,
        Job::Forward(Completion::MembershipMissing(proof)) if proof.room == room
    ));
    job
}

#[tokio::test]
async fn forward_completed_membership_loss_survives_cancel_and_new_intent_but_not_new_epoch() {
    for (stage, superseded_by) in [
        ("targets", "cancel"),
        ("link", "cancel"),
        ("link", "navigation"),
        ("link", "epoch"),
    ] {
        let mut fixture = fixture().await;
        let base = tempfile::tempdir().unwrap();
        let mut ctrl = controller(&fixture, base.path()).await;
        if stage == "targets" {
            *fixture.fault.lock().unwrap() = Fault::SourceMissing;
            begin(&mut ctrl);
        } else {
            begin(&mut ctrl);
            finish(&mut ctrl).await;
            *fixture.fault.lock().unwrap() = Fault::SourceMissing;
            confirm(&mut ctrl, TARGET);
        }
        let held = hold_completed_membership_loss(&mut ctrl, SOURCE).await;

        let neighbor = Destination {
            room: "same-label".into(),
            root: None,
        };
        let neighbor_draft = Draft {
            text: "Existing draft in the neighbor".into(),
            edit: 7,
        };
        ctrl.workspace
            .drafts
            .edit(&neighbor, neighbor_draft.clone());
        match superseded_by {
            "cancel" => ctrl.command(Command::Forward(Action::Cancel(1))),
            "navigation" => {
                ctrl.navigation.store(1, Ordering::Release);
                ctrl.command(Command::SelectRoom(
                    ctrl.epoch,
                    1,
                    "alpha".into(),
                    neighbor.room.clone(),
                ));
                assert_eq!(
                    ctrl.workspace.selection.room.as_deref(),
                    Some(neighbor.room.as_str())
                );
            }
            "epoch" => ctrl.epoch += 1,
            _ => unreachable!(),
        }
        let intent = ctrl.intent;
        let navigation = ctrl.navigation.load(Ordering::Acquire);
        ctrl.recheck_rejoined_room(TARGET.into(), "alpha");
        ctrl.complete(held);
        ctrl.reconcile_forward();

        let same_epoch = superseded_by != "epoch";
        assert_eq!(
            ctrl.denied.contains_key(SOURCE),
            same_epoch,
            "{stage} / {superseded_by}"
        );
        assert_eq!(ctrl.workspace.known_rooms.contains(SOURCE), !same_epoch);
        assert!(
            !ctrl.channels.membership_rechecks.contains_key(SOURCE),
            "an add for the target cannot invalidate the source membership stamp",
        );
        assert_eq!(
            ctrl.workspace.selection.room.as_deref(),
            Some(if same_epoch {
                neighbor.room.as_str()
            } else {
                SOURCE
            }),
        );
        assert_eq!(ctrl.intent, intent);
        assert_eq!(ctrl.navigation.load(Ordering::Acquire), navigation);
        assert!(!ctrl.denied.contains_key(TARGET));
        assert!(!ctrl.denied.contains_key(&neighbor.room));
        assert_eq!(ctrl.workspace.drafts.entries[&neighbor], neighbor_draft);
        assert!(ctrl.forward_panel().prepared.is_none());
        assert!(!ctrl.workspace.drafts.entries.contains_key(&Destination {
            room: TARGET.into(),
            root: None,
        }));
        assert!(fixture.sent.try_recv().is_err());
    }
}

#[tokio::test]
async fn forward_late_membership_loss_overlapping_rejoin_uses_the_exact_add_stamp() {
    use crate::controller::channel_directory::MembershipRecheck;

    let mut fixture = fixture().await;
    let base = tempfile::tempdir().unwrap();
    let mut ctrl = controller(&fixture, base.path()).await;
    begin(&mut ctrl);
    finish(&mut ctrl).await;
    *fixture.fault.lock().unwrap() = Fault::TargetDenied;
    confirm(&mut ctrl, TARGET);
    let held = hold_completed_membership_loss(&mut ctrl, TARGET).await;
    let old_membership_revision = ctrl.membership_revision;

    // The exact add is processed after the HTTP result, before its completion.
    // Advancing the global membership revision is not required for the stamp
    // to recognize the add.
    *fixture.fault.lock().unwrap() = Fault::None;
    ctrl.recheck_rejoined_room(TARGET.into(), "alpha");
    assert_eq!(ctrl.membership_revision, old_membership_revision);
    ctrl.command(Command::Forward(Action::Cancel(1)));
    ctrl.complete(held);

    assert!(ctrl.denied.contains_key(TARGET));
    assert!(!ctrl.denied.contains_key(SOURCE));
    assert!(!ctrl.denied.contains_key("same-label"));
    assert_eq!(ctrl.workspace.selection.room.as_deref(), Some(SOURCE));
    assert!(matches!(
        ctrl.channels.membership_rechecks.get(TARGET),
        Some(MembershipRecheck::Rejoining { retried: false, .. })
    ));
    finish(&mut ctrl).await;
    assert!(
        ctrl.denied.contains_key(TARGET),
        "a new directory must still publish the grant"
    );
    assert_eq!(
        ctrl.channels.membership_rechecks.get(TARGET),
        Some(&MembershipRecheck::Verified)
    );
    assert!(fixture.sent.try_recv().is_err());
}
