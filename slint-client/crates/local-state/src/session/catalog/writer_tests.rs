use super::*;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::channel;
use std::time::Duration;

const SERVER: &str = "https://fixture.example/prefix";
const A: &str = "fixture-a";
const B: &str = "fixture-b";
const EDITOR: &str = "editor";
const CARRIED: &str = "carried-send";
const FREE: &str = "empty-slot";

fn reservation(room: &str, id: &str, body: &str) -> crate::PendingSend {
    crate::PendingSend {
        channel_id: room.into(),
        root_id: None,
        pending_id: id.into(),
        body: body.into(),
        file_ids: vec![],
    }
}

fn describe<T>(result: Result<T>) -> &'static str {
    match result {
        Ok(_) => "accepted",
        Err(Error::AccountErased) => "stale",
        Err(Error::PendingSendExists) => "occupied",
        Err(error) => panic!("unexpected local-state error: {error}"),
    }
}

#[test]
fn late_writer_child() -> Result<()> {
    let Some(dir) = std::env::var_os("POSTROOM_WRITER_PROBE_ROOT") else {
        return Ok(());
    };
    let handle: SessionHandle = serde_json::from_str(
        &std::env::var("POSTROOM_WRITER_PROBE_HANDLE").expect("fixture handle"),
    )
    .unwrap();
    // open_local_state checks the persisted catalog and never reads a token.
    let catalog = SessionCatalog {
        root: PathBuf::from(dir).join("sessions-v2"),
        credentials: Box::new(Fake::default()),
        fail_sync_after_rename: 0.into(),
        fail_sync_retry: false.into(),
        fail_replace_before_rename: 0.into(),
    };
    let mut stale = catalog.open_local_state(&handle, SERVER, A)?.unwrap();
    assert_eq!(stale.try_draft(EDITOR, None)?, "A1 draft");
    assert_eq!(
        stale.pending_send(CARRIED, None)?.unwrap().pending_id,
        "a1-carried"
    );
    println!("PROBE ready");
    std::io::stdout().flush()?;
    let mut command = String::new();
    std::io::stdin().read_line(&mut command)?;
    assert_eq!(command.trim(), "flush");

    let edit = describe(stale.set_draft(EDITOR, None, "A1 late draft"));
    // The destination lock cannot catch an obsolete writer solely by looking
    // for an existing pending row. Also test a separate, unreserved room.
    let occupied = describe(stale.record_send(&reservation(EDITOR, "a1-conflict", "A1 conflict")));
    let reserve =
        describe(stale.record_send(&reservation(FREE, "a1-late-reserve", "A1 late send")));
    let acknowledge = describe(stale.confirm_send(crate::ConfirmedSend {
        server: SERVER,
        user_id: A,
        channel_id: CARRIED,
        root_id: None,
        pending_id: "a1-carried",
    }));
    println!("PROBE {edit} {occupied} {reserve} {acknowledge}");
    std::io::stdout().flush()?;
    Ok(())
}

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn remembered_generation_rejects_late_draft_and_pending_across_processes() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let catalog = catalog(&root, &store);
    catalog.migrate_legacy()?;
    let a1 = catalog.remember(&fixture(SERVER, A, "fake-a1"))?;
    let b = catalog.remember(&fixture(SERVER, B, "fake-b"))?;
    let mut a_setup = catalog.open_local_state(&a1, SERVER, A)?.unwrap();
    a_setup.set_draft(EDITOR, None, "A1 draft")?;
    a_setup.set_draft(CARRIED, None, "A1 sent body")?;
    a_setup.record_send(&reservation(CARRIED, "a1-carried", "A1 sent body"))?;
    let mut b_writer = catalog.open_local_state(&b, SERVER, B)?.unwrap();
    b_writer.set_draft(EDITOR, None, "B draft")?;
    b_writer.record_send(&reservation(EDITOR, "b-pending", "B draft"))?;

    let mut child = Process(
        Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "session::catalog::tests::writer_tests::late_writer_child",
                "--nocapture",
            ])
            .env("POSTROOM_WRITER_PROBE_ROOT", root.path())
            .env(
                "POSTROOM_WRITER_PROBE_HANDLE",
                serde_json::to_string(&a1).unwrap(),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?,
    );
    let output = child.0.stdout.take().unwrap();
    let (observed, events) = channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(output).lines().map_while(|line| line.ok()) {
            if let Some(message) = line.strip_prefix("PROBE ") {
                if observed.send(message.to_owned()).is_err() {
                    break;
                }
            }
        }
    });
    let next = || {
        events
            .recv_timeout(Duration::from_secs(8))
            .expect("child barrier")
    };
    assert_eq!(next(), "ready");

    let a2 = catalog.remember(&fixture(SERVER, A, "fake-a2"))?;
    assert_ne!(a1, a2);
    assert!(catalog.open_local_state(&a1, SERVER, A)?.is_none());
    let mut current = catalog.open_local_state(&a2, SERVER, A)?.unwrap();
    assert_eq!(current.try_draft(EDITOR, None)?, "A1 draft");
    assert_eq!(
        current.pending_send(CARRIED, None)?.unwrap().pending_id,
        "a1-carried"
    );
    current.set_draft(EDITOR, None, "A2 new draft")?;
    current.record_send(&reservation(EDITOR, "a2-pending", "A2 new draft"))?;
    // Reopening the exact same handle must not retire its existing writer.
    let same_handle = catalog.open_local_state(&a2, SERVER, A)?.unwrap();
    assert_eq!(same_handle.try_draft(EDITOR, None)?, "A2 new draft");
    assert_eq!(current.try_draft(EDITOR, None)?, "A2 new draft");

    let mut input = child.0.stdin.take().unwrap();
    writeln!(input, "flush")?;
    drop(input);
    let actions = next();
    assert!(child.0.wait()?.success());
    reader.join().unwrap();

    let draft = current.try_draft(EDITOR, None)?;
    let a2_pending = current.pending_send(EDITOR, None)?.map(|p| p.pending_id);
    let new_stale_pending = current.pending_send(FREE, None)?.map(|p| p.pending_id);
    let original_pending = current.pending_send(CARRIED, None)?.map(|p| p.pending_id);
    let original_draft = current.try_draft(CARRIED, None)?;
    println!("actions [edit occupied-reserve free-reserve ack] = {actions}");
    println!(
        "A final: draft={draft:?} pending={a2_pending:?} free={new_stale_pending:?} carried={original_pending:?} carried_draft={original_draft:?}"
    );
    assert_eq!(b_writer.try_draft(EDITOR, None)?, "B draft");
    assert_eq!(
        b_writer.pending_send(EDITOR, None)?.unwrap().pending_id,
        "b-pending"
    );
    assert!(catalog.load(&b)?.is_some());
    println!("B final: draft and pending unchanged");
    assert_eq!(actions, "stale stale stale stale");
    assert_eq!(draft, "A2 new draft");
    assert_eq!(a2_pending.as_deref(), Some("a2-pending"));
    assert_eq!(new_stale_pending, None);
    assert_eq!(original_pending.as_deref(), Some("a1-carried"));
    assert_eq!(original_draft, "A1 sent body");
    Ok(())
}

#[test]
fn reopens_current_writer_after_failure_before_index_publication() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let catalog = catalog(&root, &store);
    catalog.migrate_legacy()?;
    let a1 = catalog.remember(&fixture(SERVER, A, "fake-a1"))?;
    let mut before = catalog.open_local_state(&a1, SERVER, A)?.unwrap();
    before.set_draft(EDITOR, None, "A1 durable")?;
    before.record_send(&reservation(EDITOR, "a1-pending", "A1 durable"))?;

    catalog
        .fail_replace_before_rename
        .store(2, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(
        catalog.remember(&fixture(SERVER, A, "fake-a2")),
        Err(Error::DraftIo(_))
    ));

    assert_eq!(catalog.index()?.profiles, vec![a1.clone()]);
    assert_eq!(catalog.load(&a1)?.unwrap().token, "fake-a1");
    assert!(matches!(
        before.try_draft(EDITOR, None),
        Err(Error::AccountErased)
    ));
    let mut current = catalog.open_local_state(&a1, SERVER, A)?.unwrap();
    assert!(matches!(
        before.set_draft(EDITOR, None, "A1 stale after reopening"),
        Err(Error::AccountErased)
    ));
    assert!(matches!(
        before.record_send(&reservation(FREE, "a1-stale", "stale pending send")),
        Err(Error::AccountErased)
    ));
    assert_eq!(current.try_draft(EDITOR, None)?, "A1 durable");
    assert!(current.pending_send(FREE, None)?.is_none());
    current.set_draft(EDITOR, None, "A1 reopened")?;
    assert_eq!(current.try_draft(EDITOR, None)?, "A1 reopened");
    assert_eq!(
        current.pending_send(EDITOR, None)?.unwrap().pending_id,
        "a1-pending"
    );
    Ok(())
}

#[test]
fn remember_fences_writer_after_expiry() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let catalog = catalog(&root, &store);
    catalog.migrate_legacy()?;
    let a1 = catalog.remember(&fixture(SERVER, A, "fake-a1"))?;
    let mut old = catalog.open_local_state(&a1, SERVER, A)?.unwrap();
    old.set_draft(EDITOR, None, "survives renewal")?;
    old.record_send(&reservation(EDITOR, "a1-pending", "survives renewal"))?;
    catalog.forget(&a1)?;
    let a2 = catalog.remember(&fixture(SERVER, A, "fake-a2"))?;
    let current = catalog.open_local_state(&a2, SERVER, A)?.unwrap();
    assert!(matches!(
        old.set_draft(EDITOR, None, "stale"),
        Err(Error::AccountErased)
    ));
    assert_eq!(current.try_draft(EDITOR, None)?, "survives renewal");
    assert_eq!(
        current.pending_send(EDITOR, None)?.unwrap().pending_id,
        "a1-pending"
    );
    Ok(())
}

#[test]
fn session_only_reopen_keeps_writer_retired_after_failed_promotion() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let catalog = catalog(&root, &store);
    catalog.migrate_legacy()?;
    let b = catalog.remember(&fixture(SERVER, B, "fake-b"))?;
    let mut neighbor = catalog.open_local_state(&b, SERVER, B)?.unwrap();
    neighbor.set_draft(EDITOR, None, "B draft")?;
    neighbor.record_send(&reservation(EDITOR, "b-pending", "B draft"))?;

    let session_only = catalog.begin_session_only(SERVER, A, None)?;
    let mut old = catalog
        .open_session_only_local_state(&session_only, SERVER, A)?
        .unwrap();
    old.set_draft(CARRIED, None, "A sent body")?;
    old.record_send(&reservation(CARRIED, "a-carried", "A sent body"))?;

    catalog
        .fail_replace_before_rename
        .store(2, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(
        catalog.remember_session_only(&session_only, &fixture(SERVER, A, "fake-a")),
        Err(Error::DraftIo(_))
    ));
    assert_eq!(catalog.index()?.profiles, vec![b.clone()]);
    assert!(matches!(
        old.try_draft(CARRIED, None),
        Err(Error::AccountErased)
    ));

    let mut current = catalog
        .open_session_only_local_state(&session_only, SERVER, A)?
        .unwrap();
    current.set_draft(EDITOR, None, "A new draft")?;
    current.record_send(&reservation(EDITOR, "a-current", "A new draft"))?;
    let again = catalog
        .open_session_only_local_state(&session_only, SERVER, A)?
        .unwrap();
    assert_eq!(again.try_draft(EDITOR, None)?, "A new draft");
    assert_eq!(current.try_draft(EDITOR, None)?, "A new draft");

    let edit = old.set_draft(EDITOR, None, "A late flush");
    let ack = old.confirm_send(crate::ConfirmedSend {
        server: SERVER,
        user_id: A,
        channel_id: CARRIED,
        root_id: None,
        pending_id: "a-carried",
    });
    assert!(
        matches!(edit, Err(Error::AccountErased)),
        "stale flush: {edit:?}"
    );
    assert!(matches!(ack, Err(Error::AccountErased)));
    assert_eq!(current.try_draft(EDITOR, None)?, "A new draft");
    assert_eq!(
        current.pending_send(EDITOR, None)?.unwrap().pending_id,
        "a-current"
    );
    assert_eq!(current.try_draft(CARRIED, None)?, "A sent body");
    assert_eq!(
        current.pending_send(CARRIED, None)?.unwrap().pending_id,
        "a-carried"
    );
    assert_eq!(neighbor.try_draft(EDITOR, None)?, "B draft");
    assert_eq!(
        neighbor.pending_send(EDITOR, None)?.unwrap().pending_id,
        "b-pending"
    );
    Ok(())
}

#[test]
fn remembered_generation_fences_a_held_workspace_view_before_the_first_new_save() -> Result<()> {
    let root = tempfile::tempdir()?;
    let credentials = Fake::default();
    let catalog = catalog(&root, &credentials);
    catalog.migrate_legacy()?;
    let a1 = catalog.remember(&fixture(SERVER, A, "fake-a1"))?;
    let b = catalog.remember(&fixture(SERVER, B, "fake-b"))?;
    let mut stale = catalog.open_local_state(&a1, SERVER, A)?.unwrap();
    let mut neighbor = catalog.open_local_state(&b, SERVER, B)?.unwrap();
    let view = |offset| crate::WorkspaceView {
        team: "team".into(),
        room: EDITOR.into(),
        thread: None,
        context: None,
        channel: crate::ViewPosition {
            offset,
            ..Default::default()
        },
        reply: crate::ViewPosition::default(),
    };

    let original = view(1.0);
    let held = view(2.0);
    let next = view(3.0);
    let b_view = view(4.0);
    let (_, a_revision) = stale.workspace_view_state()?;
    let a_revision = stale.set_workspace_view(&a_revision, &original)?.unwrap();
    let (_, b_revision) = neighbor.workspace_view_state()?;
    let b_revision = neighbor.set_workspace_view(&b_revision, &b_view)?.unwrap();
    let a_send = reservation(CARRIED, "a-pending", "A sent body");
    let b_send = reservation(CARRIED, "b-pending", "B sent body");
    stale.record_send(&a_send)?;
    stale.set_draft(CARRIED, None, "A newer draft")?;
    neighbor.record_send(&b_send)?;
    neighbor.set_draft(CARRIED, None, "B newer draft")?;

    let a2 = catalog.remember(&fixture(SERVER, A, "fake-a2"))?;
    assert_ne!(a1, a2);
    assert!(catalog.open_local_state(&a1, SERVER, A)?.is_none());
    // The generation check must reject the delayed save before any A2 write.
    assert!(matches!(
        stale.set_workspace_view(&a_revision, &held),
        Err(Error::AccountErased)
    ));
    let current = catalog.open_local_state(&a2, SERVER, A)?.unwrap();
    let (saved, revision) = current.workspace_view_state()?;
    assert_eq!(saved, Some(original));
    assert!(current.set_workspace_view(&revision, &next)?.is_some());

    let reopened = catalog.open_local_state(&a2, SERVER, A)?.unwrap();
    assert_eq!(reopened.workspace_view()?, Some(next));
    assert_eq!(reopened.try_draft(CARRIED, None)?, "A newer draft");
    assert_eq!(reopened.pending_sends()?, [a_send]);
    let (saved, revision) = neighbor.workspace_view_state()?;
    assert_eq!(saved, Some(b_view));
    assert!(revision == b_revision);
    assert_eq!(neighbor.try_draft(CARRIED, None)?, "B newer draft");
    assert_eq!(neighbor.pending_sends()?, [b_send]);
    Ok(())
}
