use super::*;
use local_state::{Error, ViewPosition};
use std::{fs, path::Path};

const SERVER: &str = "https://fixture.example/postroom";
const ACCOUNT: &str = "viewer";

fn open(root: &Path) -> LocalState {
    LocalState::open_at(root, SERVER, ACCOUNT).unwrap()
}

fn view(room: &str, thread: Option<&str>, offset: f32) -> WorkspaceView {
    WorkspaceView {
        team: "team".into(),
        room: room.into(),
        thread: thread.map(str::to_owned),
        context: None,
        channel: ViewPosition {
            offset,
            ..Default::default()
        },
        reply: ViewPosition::default(),
    }
}

fn write(store: &LocalState, view: &WorkspaceView) -> WorkspaceViewRevision {
    let (_, expected) = store.workspace_view_state().unwrap();
    store.set_workspace_view(&expected, view).unwrap().unwrap()
}

fn only_view_record(root: &Path) -> std::path::PathBuf {
    fs::read_dir(root.join("drafts-v1"))
        .unwrap()
        .map(|entry| entry.unwrap().path().join("workspace-view-v1.json"))
        .find(|path| path.is_file())
        .unwrap()
}

#[test]
fn coalesces_distinct_positions_and_skips_duplicate_or_reverted_positions() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path());
    let initial = view("room", None, 10.0);
    let initial_revision = write(&store, &initial);
    let mut memory = WorkspaceMemory::load(open(root.path())).unwrap();
    let now = Instant::now();
    let first = view("room", None, 20.0);
    let latest = view("room", None, 30.0);

    assert_eq!(memory.saved(), Some(&initial));
    memory.observe(initial.clone(), now);
    assert_eq!(memory.next_flush_at(), None);
    memory.observe(first.clone(), now);
    memory.observe(initial, now + Duration::from_millis(10));
    assert_eq!(memory.next_flush_at(), None);
    assert!(memory.flush().unwrap());
    assert!(store.workspace_view_state().unwrap().1 == initial_revision);

    memory.observe(first, now);
    let changed = now + Duration::from_millis(100);
    memory.observe(latest.clone(), changed);
    let due = changed + QUIET_PERIOD;
    memory.observe(latest.clone(), due - Duration::from_millis(1));
    assert_eq!(memory.next_flush_at(), Some(due));
    assert!(memory.flush_due(due - Duration::from_millis(1)).unwrap());
    assert!(store.workspace_view_state().unwrap().1 == initial_revision);
    assert!(memory.flush_due(due).unwrap());
    assert_eq!(memory.saved(), Some(&latest));
    assert_eq!(
        open(root.path()).workspace_view().unwrap(),
        Some(latest.clone())
    );

    let revision = store.workspace_view_state().unwrap().1;
    memory.observe(latest, due + QUIET_PERIOD);
    assert!(memory.flush().unwrap());
    assert!(store.workspace_view_state().unwrap().1 == revision);
}

#[test]
fn continuous_scroll_hits_one_bounded_deadline_and_can_start_another_batch() {
    let root = tempfile::tempdir().unwrap();
    let mut memory = WorkspaceMemory::load(open(root.path())).unwrap();
    let now = Instant::now();
    let step = Duration::from_millis(100);
    for sample in 0..20 {
        let time = now + step * sample;
        memory.observe(view("room", None, sample as f32), time);
        assert!(memory.flush_due(time).unwrap());
        assert_eq!(memory.saved(), None);
    }
    assert_eq!(memory.next_flush_at(), Some(now + MAX_DELAY));
    memory.observe(view("room", None, 20.0), now + MAX_DELAY);
    assert!(memory.flush_due(now + MAX_DELAY).unwrap());
    assert_eq!(memory.saved(), Some(&view("room", None, 20.0)));

    let next = now + MAX_DELAY + step;
    memory.observe(view("room", None, 21.0), next);
    assert_eq!(memory.next_flush_at(), Some(next + QUIET_PERIOD));
    assert!(
        memory.flush().unwrap(),
        "explicit exit flush bypasses debounce"
    );
    assert_eq!(
        open(root.path()).workspace_view().unwrap(),
        Some(view("room", None, 21.0))
    );
}

#[test]
fn second_handle_clear_and_new_route_retire_pending_and_repeated_old_samples() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path());
    let other = open(root.path());
    let revoked = view("revoked", None, 0.0);
    let revision = write(&store, &revoked);
    let mut memory = WorkspaceMemory::load(open(root.path())).unwrap();
    let now = Instant::now();
    let queued = view("revoked", None, 10.0);
    memory.observe(queued.clone(), now);

    let (cleared, tombstone) = other
        .clear_workspace_view(&revision, "team", Some("revoked"), None)
        .unwrap()
        .unwrap();
    assert!(cleared);
    let allowed = view("allowed", None, 3.0);
    let accepted = other
        .set_workspace_view(&tombstone, &allowed)
        .unwrap()
        .unwrap();

    assert!(!memory.flush().unwrap());
    assert_eq!(memory.saved(), Some(&allowed));
    for sample in 1..=3 {
        memory.observe(queued.clone(), now + Duration::from_secs(sample));
        assert_eq!(memory.next_flush_at(), None);
        assert!(memory.flush().unwrap());
    }
    assert!(store.workspace_view_state().unwrap().1 == accepted);
    assert_eq!(store.workspace_view().unwrap(), Some(allowed));

    memory.reload().unwrap();
    let fresh = view("confirmed", None, 4.0);
    memory.observe(fresh.clone(), now);
    assert!(memory.flush().unwrap());
    assert_eq!(store.workspace_view().unwrap(), Some(fresh));
}

#[test]
fn scoped_clear_retires_pending_thread_and_preserves_a_different_saved_address() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path());
    let saved = view("room", Some("surviving"), 20.0);
    let before = write(&store, &saved);
    let mut memory = WorkspaceMemory::load(open(root.path())).unwrap();
    let pending = view("room", Some("retired"), 10.0);
    memory.observe(pending.clone(), Instant::now());

    assert!(
        memory
            .revoke("team", Some("room"), Some("retired"))
            .unwrap()
    );
    let (view, barrier) = store.workspace_view_state().unwrap();
    assert_ne!(memory.saved(), Some(&pending));
    assert_eq!(view.as_ref(), memory.saved());
    assert_eq!(view, Some(saved));
    assert!(
        before != barrier,
        "even a nonmatching clear must fence old handles"
    );
    assert_eq!(memory.next_flush_at(), None);
    memory.observe(pending.clone(), Instant::now());
    assert!(memory.flush().unwrap());
    assert_eq!(memory.next_flush_at(), None);
    assert!(
        open(root.path())
            .set_workspace_view(&before, &pending)
            .unwrap()
            .is_none()
    );
}

#[test]
fn successful_revoke_keeps_an_already_authorized_pending_view_outside_its_scope() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path());
    write(&store, &view("revoked", None, 0.0));
    let mut memory = WorkspaceMemory::load(open(root.path())).unwrap();
    let allowed = view("allowed", Some("thread"), 10.0);
    let now = Instant::now();
    memory.observe(allowed.clone(), now);
    let due = memory.next_flush_at();

    assert!(memory.revoke("team", Some("revoked"), None).unwrap());
    assert_eq!(memory.saved(), None);
    assert_eq!(store.workspace_view().unwrap(), None);
    assert_eq!(memory.next_flush_at(), due);
    memory.observe(view("revoked", None, 100.0), now + MAX_DELAY);
    assert!(memory.flush().unwrap());
    assert_eq!(store.workspace_view().unwrap(), Some(allowed));
}

#[test]
fn conflicted_revoke_refreshes_without_retrying_or_rebasing_a_pending_save() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path());
    let other = open(root.path());
    write(&store, &view("revoked", None, 0.0));
    let mut memory = WorkspaceMemory::load(open(root.path())).unwrap();
    memory.observe(view("uncommitted", None, 100.0), Instant::now());
    let newer = view("other", None, 12.0);
    let accepted = write(&other, &newer);

    assert!(!memory.revoke("team", Some("revoked"), None).unwrap());
    assert_eq!(memory.saved(), Some(&newer));
    assert!(store.workspace_view_state().unwrap().1 == accepted);
    assert_eq!(memory.next_flush_at(), None);
    // An explicit caller retry fences the revoked address while retaining B.
    assert!(memory.revoke("team", Some("revoked"), None).unwrap());
    assert!(store.workspace_view_state().unwrap().1 != accepted);
    assert!(memory.flush().unwrap());
    assert_eq!(store.workspace_view().unwrap(), Some(newer));
}

#[test]
fn interrupted_save_keeps_its_original_token_and_will_not_overwrite_a_newer_save() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path());
    let original = view("original", None, 0.0);
    let revision = write(&store, &original);
    let mut memory = WorkspaceMemory::load(open(root.path())).unwrap();
    memory.observe(view("queued", None, 10.0), Instant::now());
    let due = memory.next_flush_at();

    // Interrupt acquisition of the real local-state write lock without
    // changing permissions or depending on asynchronous filesystem timing.
    let lock = root.path().join("drafts-v1").join(".updates.lock");
    fs::remove_file(&lock).unwrap();
    fs::create_dir(&lock).unwrap();
    assert!(matches!(memory.flush(), Err(Error::DraftIo(_))));
    assert_eq!(memory.saved(), Some(&original));
    assert_eq!(memory.next_flush_at(), due);
    fs::remove_dir(&lock).unwrap();

    assert!(store.workspace_view_state().unwrap().1 == revision);
    let other = open(root.path());
    let newer = view("newer", None, 15.0);
    let accepted = write(&other, &newer);
    assert!(!memory.flush().unwrap());
    assert_eq!(memory.next_flush_at(), None);
    assert_eq!(store.workspace_view().unwrap(), Some(newer));
    assert!(store.workspace_view_state().unwrap().1 == accepted);
}

#[test]
fn erased_generation_rejects_pending_work_without_recreating_the_view() {
    let root = tempfile::tempdir().unwrap();
    let old = open(root.path());
    let mut eraser = open(root.path());
    let mut memory = WorkspaceMemory::load(old).unwrap();
    memory.observe(view("old", None, 7.0), Instant::now());
    eraser.erase_account().unwrap();
    let fresh = open(root.path());
    let confirmed = view("fresh", None, 8.0);
    let revision = write(&fresh, &confirmed);

    assert!(matches!(memory.flush(), Err(Error::AccountErased)));
    assert_eq!(fresh.workspace_view().unwrap(), Some(confirmed));
    assert!(fresh.workspace_view_state().unwrap().1 == revision);
}

#[test]
fn corrupt_route_recovers_without_replaying_a_held_view_or_touching_other_data() {
    let root = tempfile::tempdir().unwrap();
    let mut store = open(root.path());
    let revoked = view("revoked", None, 1.0);
    let held_revision = write(&store, &revoked);
    let mut stale = WorkspaceMemory::load(open(root.path())).unwrap();
    let held = view("revoked", None, 2.0);
    stale.observe(held.clone(), Instant::now());
    store.set_workspace_name("Account A").unwrap();
    let pending = local_state::PendingSend {
        pending_id: "held-send".into(),
        channel_id: "draft-room".into(),
        root_id: None,
        body: "pending post".into(),
        file_ids: vec![],
    };
    store.record_send(&pending).unwrap();
    store.set_draft("draft-room", None, "newer draft").unwrap();

    let record = only_view_record(root.path());
    let other = || LocalState::open_at(root.path(), SERVER, "other").unwrap();
    let neighbor = view("neighbor", None, 3.0);
    let neighbor_revision = write(&other(), &neighbor);
    other().set_workspace_name("Account B").unwrap();

    fs::write(&record, br#"{"revision":1,"view":{"room":"revoked""#).unwrap();
    assert!(matches!(
        store.workspace_view(),
        Err(Error::InvalidLocalRecord)
    ));
    assert!(
        !stale.flush().unwrap(),
        "the held route must not be replayed"
    );
    assert_eq!(store.workspace_view().unwrap(), None);
    stale.observe(held.clone(), Instant::now());
    assert_eq!(stale.next_flush_at(), None);

    let mut repaired = WorkspaceMemory::load(open(root.path())).unwrap();
    assert_eq!(repaired.saved(), None);
    let allowed = view("allowed", None, 4.0);
    repaired.observe(allowed.clone(), Instant::now());
    assert!(repaired.flush().unwrap());

    let reopened = open(root.path());
    assert_eq!(reopened.workspace_view().unwrap(), Some(allowed));
    assert!(
        reopened
            .set_workspace_view(&held_revision, &held)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        reopened.workspace_name().unwrap().as_deref(),
        Some("Account A")
    );
    assert_eq!(
        reopened.try_draft("draft-room", None).unwrap(),
        "newer draft"
    );
    assert_eq!(reopened.pending_sends().unwrap(), [pending]);
    let (saved, revision) = other().workspace_view_state().unwrap();
    assert_eq!(saved, Some(neighbor));
    assert!(revision == neighbor_revision);
    assert_eq!(
        other().workspace_name().unwrap().as_deref(),
        Some("Account B")
    );
}

#[test]
fn a_new_worker_can_load_after_structural_corruption() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path());
    let revoked = view("revoked", None, 1.0);
    let old = write(&store, &revoked);
    let record = only_view_record(root.path());
    fs::write(&record, b"not-json").unwrap();
    assert_eq!(
        WorkspaceMemory::load(open(root.path())).unwrap().saved(),
        None
    );
    assert!(store.set_workspace_view(&old, &revoked).unwrap().is_none());

    fs::remove_file(&record).unwrap();
    fs::create_dir(&record).unwrap();
    assert!(matches!(
        WorkspaceMemory::load(open(root.path())),
        Err(Error::InvalidLocalRecord)
    ));
    assert!(record.is_dir());
}

#[test]
fn repeated_revoke_leaves_the_same_address_in_another_account_unchanged() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path());
    let route = view("same-room", Some("same-thread"), 1.0);
    write(&store, &route);
    let mut memory = WorkspaceMemory::load(open(root.path())).unwrap();

    let record = only_view_record(root.path());
    let other = LocalState::open_at(root.path(), SERVER, "other").unwrap();
    let expected = write(&other, &route);
    let other_path = fs::read_dir(root.path().join("drafts-v1"))
        .unwrap()
        .map(|entry| entry.unwrap().path().join("workspace-view-v1.json"))
        .filter(|path| path.is_file())
        .find(|path| *path != record)
        .unwrap();
    let bytes = fs::read(&other_path).unwrap();

    assert!(
        memory
            .revoke("team", Some("same-room"), Some("same-thread"))
            .unwrap()
    );
    assert_eq!(store.workspace_view().unwrap(), None);
    assert!(
        memory
            .revoke("team", Some("same-room"), Some("same-thread"))
            .unwrap()
    );
    let (saved, revision) = other.workspace_view_state().unwrap();
    assert_eq!(saved, Some(route));
    assert!(revision == expected);
    assert_eq!(fs::read(other_path).unwrap(), bytes);
}

#[test]
fn revoking_one_account_leaves_a_corrupt_record_of_another_account_untouched() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path());
    let route = view("same-room", Some("same-thread"), 1.0);
    write(&store, &route);
    let mut memory = WorkspaceMemory::load(open(root.path())).unwrap();
    let record = only_view_record(root.path());

    let other = LocalState::open_at(root.path(), SERVER, "other").unwrap();
    write(&other, &route);
    let other_path = fs::read_dir(root.path().join("drafts-v1"))
        .unwrap()
        .map(|entry| entry.unwrap().path().join("workspace-view-v1.json"))
        .filter(|path| path.is_file())
        .find(|path| *path != record)
        .unwrap();
    let corrupt = b"corrupt route";
    fs::write(&other_path, corrupt).unwrap();

    assert!(
        memory
            .revoke("team", Some("same-room"), Some("same-thread"))
            .unwrap()
    );
    assert_eq!(store.workspace_view().unwrap(), None);
    assert_eq!(fs::read(other_path).unwrap(), corrupt);
    assert!(matches!(
        other.workspace_view_state(),
        Err(Error::InvalidLocalRecord)
    ));
}

#[test]
fn retired_worker_cannot_revoke_the_same_address_in_a_new_generation() {
    let root = tempfile::tempdir().unwrap();
    let store = open(root.path());
    let route = view("same-room", Some("same-thread"), 1.0);
    write(&store, &route);
    let mut memory = WorkspaceMemory::load(open(root.path())).unwrap();

    open(root.path()).erase_account().unwrap();
    let fresh = open(root.path());
    let expected = write(&fresh, &route);
    let record = only_view_record(root.path());
    let bytes = fs::read(&record).unwrap();

    for _ in 0..2 {
        assert!(matches!(
            memory.revoke("team", Some("same-room"), Some("same-thread")),
            Err(Error::AccountErased)
        ));
    }
    assert!(matches!(memory.reload(), Err(Error::AccountErased)));
    let (saved, revision) = fresh.workspace_view_state().unwrap();
    assert_eq!(saved, Some(route));
    assert!(revision == expected);
    assert_eq!(fs::read(record).unwrap(), bytes);
}
