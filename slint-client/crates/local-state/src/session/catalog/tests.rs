use super::*;
use std::{
    collections::HashMap,
    sync::{Arc, Barrier, Mutex},
};

#[derive(Default)]
struct Store {
    legacy: Option<SavedSession>,
    sessions: HashMap<SessionHandle, SavedSession>,
    fail_after_write: bool,
    fail_readback: bool,
    fail_delete: bool,
    fail_after_consume: bool,
    unavailable: bool,
    invalid_legacy: bool,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<Store>>);

fn copy(session: &SavedSession) -> SavedSession {
    SavedSession {
        server: session.server.clone(),
        user_id: session.user_id.clone(),
        token: session.token.clone(),
        login_session: session.login_session,
    }
}

fn check(store: &Store) -> Result<()> {
    if store.unavailable {
        return Err(Error::CredentialStoreUnavailable);
    }
    Ok(())
}

impl Credentials for Fake {
    fn legacy(&self) -> Result<Option<SavedSession>> {
        let store = self.0.lock().unwrap();
        check(&store)?;
        if store.invalid_legacy {
            return Err(Error::InvalidSessionRecord);
        }
        Ok(store.legacy.as_ref().map(copy))
    }

    fn consume_legacy(&self, expected: &SavedSession) -> Result<bool> {
        let mut store = self.0.lock().unwrap();
        if store.legacy.as_ref().is_some_and(|old| {
            old.server != expected.server
                || old.user_id != expected.user_id
                || old.token != expected.token
                || old.login_session != expected.login_session
        }) {
            return Ok(false);
        }
        store.legacy = None;
        if store.fail_after_consume {
            return Err(Error::CredentialStoreAccessFailed);
        }
        Ok(true)
    }

    fn read(&self, handle: &SessionHandle) -> Result<Option<SavedSession>> {
        let store = self.0.lock().unwrap();
        check(&store)?;
        if store.fail_readback {
            return Err(Error::CredentialStoreAccessFailed);
        }
        Ok(store.sessions.get(handle).map(copy))
    }

    fn write(&self, handle: &SessionHandle, session: &SavedSession) -> Result<()> {
        let mut store = self.0.lock().unwrap();
        check(&store)?;
        store.sessions.insert(handle.clone(), copy(session));
        if store.fail_after_write {
            return Err(Error::CredentialStoreAccessFailed);
        }
        Ok(())
    }

    fn delete(&self, handle: &SessionHandle) -> Result<()> {
        let mut store = self.0.lock().unwrap();
        check(&store)?;
        if store.fail_delete {
            return Err(Error::CredentialStoreAccessFailed);
        }
        store.sessions.remove(handle);
        Ok(())
    }
}

fn fixture(server: &str, user: &str, token: &str) -> SavedSession {
    SavedSession {
        server: server.to_owned(),
        user_id: user.to_owned(),
        token: token.to_owned(),
        login_session: false,
    }
}

fn catalog(root: &tempfile::TempDir, store: &Fake) -> SessionCatalog {
    SessionCatalog {
        root: root.path().join("sessions-v2"),
        credentials: Box::new(store.clone()),
        fail_sync_after_rename: 0.into(),
        fail_sync_retry: false.into(),
        fail_replace_before_rename: 0.into(),
    }
}

#[test]
fn replace_selected_after_reauth_preserves_work_and_refuses_newer_selection() -> Result<()> {
    for decision in ["keep", "select-b", "return-to-a", "replace-a"] {
        let root = tempfile::tempdir()?;
        let store = Fake::default();
        let original = catalog(&root, &store);
        let concurrent = catalog(&root, &store);
        original.migrate_legacy()?;
        let a2 = fixture("https://a.example", "same-id", "expired");
        let a = original.remember(&a2)?;
        let b1 = fixture("https://b.example", "same-id", "other");
        let b = original.remember(&b1)?;
        assert!(original.set_active(&a)?);
        let revision = original.index()?.active_revision;
        let mut a_work = original
            .open_local_state(&a, &a2.server, &a2.user_id)?
            .unwrap();
        a_work.set_draft("room", None, "draft A")?;
        record_pending(&mut a_work, "pending-a")?;
        let mut b_work = original
            .open_local_state(&b, &b1.server, &b1.user_id)?
            .unwrap();
        b_work.set_draft("room", None, "draft B")?;
        let a3 = fixture(&a2.server, &a2.user_id, "concurrent");
        match decision {
            "select-b" => assert!(concurrent.set_active(&b)?),
            "return-to-a" => {
                assert!(concurrent.set_active(&b)?);
                assert!(concurrent.set_active(&a)?);
            }
            "replace-a" => {
                concurrent.remember(&a3)?;
            }
            _ => {}
        }
        let before = original.index()?;
        assert!(
            original
                .replace_selected_after_reauth(&b1, &a, revision)?
                .is_none()
        );
        let fresh = fixture(&a2.server, &a2.user_id, "fresh");
        let actual = original.replace_selected_after_reauth(&fresh, &a, revision)?;
        let after = original.index()?;
        if decision == "keep" {
            let replaced = actual.unwrap();
            assert_ne!(a, replaced);
            assert_eq!(after.active.as_ref(), Some(&replaced));
            assert_eq!(after.profiles, [replaced.clone(), b.clone()]);
            assert_eq!(after.active_revision, revision + 1);
            assert!(original.load(&a)?.is_none());
            assert_eq!(original.load(&replaced)?.unwrap().token, fresh.token);
        } else {
            assert!(actual.is_none());
            assert_eq!(after.active, before.active);
            assert_eq!(after.active_revision, before.active_revision);
            assert_eq!(after.profiles, before.profiles);
            let current = &after.profiles[0];
            let expected = if decision == "replace-a" { &a3 } else { &a2 };
            assert_eq!(original.load(current)?.unwrap().token, expected.token);
        }
        let a_work = original
            .open_local_state(&after.profiles[0], &a2.server, &a2.user_id)?
            .unwrap();
        assert_eq!(a_work.try_draft("room", None)?, "draft A");
        assert_eq!(a_work.pending_sends()?[0].pending_id, "pending-a");
        assert_eq!(original.load(&b)?.unwrap().token, b1.token);
        assert_eq!(b_work.try_draft("room", None)?, "draft B");
    }
    Ok(())
}

#[test]
fn failed_reauth_publication_keeps_the_live_writer_until_commit() -> Result<()> {
    use std::sync::atomic::Ordering::SeqCst;

    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let replacing = catalog(&root, &store);
    let concurrent = catalog(&root, &store);
    replacing.migrate_legacy()?;
    let original = fixture("https://a.example", "same-id", "original");
    let a2 = replacing.remember(&original)?;
    assert!(replacing.set_active(&a2)?);
    let before = concurrent.index()?;
    let mut writer = concurrent
        .open_local_state(&a2, &original.server, &original.user_id)?
        .unwrap();
    writer.set_draft("room", None, "draft before recovery")?;
    record_pending(&mut writer, "a2-pending")?;

    let replacement = fixture(&original.server, &original.user_id, "replacement");
    // The first rename journals the candidate. Fail the publication rename.
    replacing.fail_replace_before_rename.store(2, SeqCst);
    assert!(matches!(
        replacing.replace_selected_after_reauth(&replacement, &a2, before.active_revision),
        Err(Error::DraftIo(_))
    ));
    let unchanged = concurrent.index()?;
    assert_eq!(unchanged.active.as_ref(), Some(&a2));
    assert_eq!(unchanged.active_revision, before.active_revision);
    assert_eq!(concurrent.load(&a2)?.unwrap().token, original.token);
    // Keep using the exact writer opened before the failed replacement.
    writer.set_draft("room", None, "draft after failed recovery")?;
    assert_eq!(
        writer.try_draft("room", None)?,
        "draft after failed recovery"
    );

    // An error after the rename has an uncertain durability outcome. It must
    // keep the previous writer fenced and preserve the new handle for recovery.
    replacing.fail_sync_after_rename.store(2, SeqCst);
    replacing.fail_sync_retry.store(true, SeqCst);
    let new =
        match replacing.replace_selected_after_reauth(&replacement, &a2, before.active_revision) {
            Err(Error::SessionCommitUncertain { handle }) => handle,
            other => panic!("expected an uncertain publication, got {other:?}"),
        };
    assert!(matches!(
        writer.set_draft("room", None, "late stale write"),
        Err(Error::AccountErased)
    ));
    let reopened = catalog(&root, &store);
    assert_eq!(reopened.index()?.active.as_ref(), Some(&new));
    let current = reopened
        .open_local_state(&new, &original.server, &original.user_id)?
        .unwrap();
    assert_eq!(
        current.try_draft("room", None)?,
        "draft after failed recovery"
    );
    assert_eq!(current.pending_sends()?[0].pending_id, "a2-pending");
    Ok(())
}

#[test]
fn cancelled_add_and_selection_of_the_same_handle_are_serialized() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let adding = catalog(&root, &store);
    let switching = catalog(&root, &store);
    adding.migrate_legacy()?;
    let source = adding.remember(&fixture(
        "https://source.example",
        "same-id",
        "source-token",
    ))?;
    assert!(adding.set_active(&source)?);
    let revision = adding.index()?.active_revision;
    let pending = fixture("https://target.example", "same-id", "target-token");
    let staged = adding
        .remember_new_for_switch(&pending, &source, revision)?
        .unwrap();
    let mut work = adding
        .open_local_state(&staged, &pending.server, &pending.user_id)?
        .unwrap();
    work.set_draft("room", None, "preserve draft")?;
    record_pending(&mut work, "preserve-outbox")?;
    drop(work);

    let barrier = Barrier::new(2);
    let (removed, selected) = std::thread::scope(|scope| {
        let remove = scope.spawn(|| {
            barrier.wait();
            adding.forget_unaccepted_add(&staged, &source, revision)
        });
        let select = scope.spawn(|| {
            barrier.wait();
            switching.set_active_if(&staged, Some(&source), revision)
        });
        (remove.join().unwrap(), select.join().unwrap())
    });
    let selected = selected?;
    let index = switching.index()?;
    let surviving = if selected {
        assert_eq!(removed?, SessionRemoval::Stale);
        assert_eq!(index.active.as_ref(), Some(&staged));
        assert_eq!(index.profiles, [source, staged.clone()]);
        assert_eq!(switching.load(&staged)?.unwrap().token, pending.token);
        staged
    } else {
        assert_eq!(removed?, SessionRemoval::Removed);
        assert_eq!(index.active.as_ref(), Some(&source));
        assert_eq!(index.profiles, [source]);
        assert!(switching.load(&staged)?.is_none());
        let fresh = switching.remember(&pending)?;
        assert_ne!(fresh, staged);
        fresh
    };
    let work = switching
        .open_local_state(&surviving, &pending.server, &pending.user_id)?
        .unwrap();
    assert_eq!(work.try_draft("room", None)?, "preserve draft");
    assert_eq!(
        work.pending_send("room", None)?.unwrap().pending_id,
        "preserve-outbox"
    );
    Ok(())
}

#[test]
fn cancelled_add_preserves_a_handle_previously_selected_by_another_catalog() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let adding = catalog(&root, &store);
    let switching = catalog(&root, &store);
    adding.migrate_legacy()?;
    let source = adding.remember(&fixture(
        "https://source.example",
        "same-id",
        "source-token",
    ))?;
    assert!(adding.set_active(&source)?);
    let revision = adding.index()?.active_revision;
    let pending = fixture("https://target.example", "same-id", "target-token");
    let staged = adding
        .remember_new_for_switch(&pending, &source, revision)?
        .unwrap();

    assert!(switching.set_active_if(&staged, Some(&source), revision)?);
    assert_eq!(
        adding.forget_unaccepted_add(&staged, &source, revision)?,
        SessionRemoval::Stale
    );
    assert_eq!(switching.index()?.active.as_ref(), Some(&staged));
    assert!(switching.set_active_if(&source, Some(&staged), revision + 1)?);
    assert_eq!(
        adding.forget_unaccepted_add(&staged, &source, revision)?,
        SessionRemoval::Stale
    );
    let index = adding.index()?;
    assert_eq!(index.active.as_ref(), Some(&source));
    assert_eq!(index.active_revision, revision + 2);
    assert_eq!(index.profiles, [source, staged.clone()]);
    assert_eq!(adding.load(&staged)?.unwrap().token, pending.token);
    Ok(())
}

#[test]
fn cancelled_add_prevents_later_selection_of_its_exact_generation() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let adding = catalog(&root, &store);
    let switching = catalog(&root, &store);
    adding.migrate_legacy()?;
    let source = adding.remember(&fixture(
        "https://source.example",
        "same-id",
        "source-token",
    ))?;
    assert!(adding.set_active(&source)?);
    let revision = adding.index()?.active_revision;
    let pending = fixture("https://target.example", "same-id", "target-token");
    let staged = adding
        .remember_new_for_switch(&pending, &source, revision)?
        .unwrap();

    assert_eq!(
        adding.forget_unaccepted_add(&staged, &source, revision)?,
        SessionRemoval::Removed
    );
    assert!(!switching.set_active_if(&staged, Some(&source), revision)?);
    assert!(switching.load(&staged)?.is_none());

    let newer = switching.remember(&fixture(&pending.server, &pending.user_id, "new-token"))?;
    assert_ne!(staged, newer);
    assert_eq!(
        adding.forget_unaccepted_add(&staged, &source, revision)?,
        SessionRemoval::Removed
    );
    let index = switching.index()?;
    assert_eq!(index.active.as_ref(), Some(&source));
    assert_eq!(index.active_revision, revision);
    assert_eq!(index.profiles, [source, newer.clone()]);
    assert_eq!(switching.load(&newer)?.unwrap().token, "new-token");
    Ok(())
}

#[test]
fn concurrent_add_preserves_the_first_handle_and_rejects_duplicate_credentials() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let first = catalog(&root, &store);
    let second = catalog(&root, &store);
    first.migrate_legacy()?;
    let source = fixture("https://source.example", "same-id", "source-token");
    let a = first.remember(&source)?;
    assert!(first.set_active(&a)?);
    let revision = first.index()?.active_revision;
    let mut a_writer = first
        .open_local_state(&a, &source.server, &source.user_id)?
        .unwrap();
    a_writer.set_draft("room", None, "A draft")?;
    let left = fixture("https://target.example", "same-id", "first-token");
    let right = fixture(&left.server, &left.user_id, "second-token");
    assert!(
        first
            .remember_new_for_switch(&left, &a, revision - 1)?
            .is_none()
    );

    let barrier = Barrier::new(2);
    let (one, two) = std::thread::scope(|scope| {
        let one = scope.spawn(|| {
            barrier.wait();
            first.remember_new_for_switch(&left, &a, revision)
        });
        let two = scope.spawn(|| {
            barrier.wait();
            second.remember_new_for_switch(&right, &a, revision)
        });
        (one.join().unwrap(), two.join().unwrap())
    });
    let (b, rejected, winning_token) = match (one, two) {
        (
            Ok(Some(b)),
            Err(Error::SessionScopeConflict {
                remembered: Some(rejected),
            }),
        ) => (b, rejected, &left.token),
        (
            Err(Error::SessionScopeConflict {
                remembered: Some(rejected),
            }),
            Ok(Some(b)),
        ) => (b, rejected, &right.token),
        result => panic!("expected one new account and one duplicate: {result:?}"),
    };
    assert_eq!(b, rejected);
    let mut b_writer = first
        .open_local_state(&b, &left.server, &left.user_id)?
        .unwrap();
    b_writer.set_draft("room", None, "B draft")?;
    drop(b_writer);
    assert!(matches!(
        second.remember_new_for_switch(&left, &a, revision),
        Err(Error::SessionScopeConflict { remembered: Some(handle) }) if handle == b
    ));

    let third = fixture("https://third.example", "same-id", "third-token");
    assert!(
        second
            .remember_new_for_switch(&third, &a, revision)?
            .is_none()
    );

    let index = first.index()?;
    assert_eq!(index.profiles, [a.clone(), b.clone()]);
    assert_eq!(index.active, Some(a));
    assert_eq!(index.active_revision, revision);
    assert_eq!(&first.load(&b)?.unwrap().token, winning_token);
    assert_eq!(a_writer.try_draft("room", None)?, "A draft");
    let b_writer = second
        .open_local_state(&b, &left.server, &left.user_id)?
        .unwrap();
    assert_eq!(b_writer.try_draft("room", None)?, "B draft");
    Ok(())
}

#[test]
fn accounts_have_independent_secrets_order_and_selection() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let first = catalog(&root, &store);
    let second = catalog(&root, &store);
    first.migrate_legacy()?;
    let a = first.remember(&fixture(
        "https://fixture.example/one",
        "same-id",
        "alpha-token",
    ))?;
    let b = second.remember(&fixture(
        "https://other.example/two",
        "same-id",
        "bravo-token",
    ))?;
    let c = first.remember(&fixture(
        "https://fixture.example/one",
        "other-id",
        "charlie-token",
    ))?;
    assert_ne!(a.account_key(), b.account_key());
    assert_ne!(a.account_key(), c.account_key());
    let order = vec![a.clone(), b.clone(), c.clone()];
    assert_eq!(first.index()?.profiles, order);
    assert!(second.set_active(&b)?);
    let next = vec![c.clone(), b.clone(), a.clone()];
    assert!(matches!(
        first.reorder(&order, &[a.clone(), a.clone(), b.clone()]),
        Err(Error::InvalidSessionRecord)
    ));
    assert!(second.reorder(&order, &next)?);
    assert!(!first.reorder(&order, &order)?);
    assert_eq!(first.index()?.profiles, next);
    assert_eq!(first.index()?.active, Some(b.clone()));
    for (handle, token) in [
        (&a, "alpha-token"),
        (&b, "bravo-token"),
        (&c, "charlie-token"),
    ] {
        assert_eq!(second.load(handle)?.unwrap().token, token);
        let index = fs::read_to_string(first.root.join(INDEX))?;
        assert!(!index.contains(token));
        assert!(!index.contains("fixture.example"));
        assert!(!index.contains("other.example"));
        assert!(!index.contains("same-id"));
        assert!(!index.contains("other-id"));
    }
    Ok(())
}

#[test]
fn partially_written_replacement_leaves_prior_handle_usable() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let first = catalog(&root, &store);
    first.migrate_legacy()?;
    let old = first.remember(&fixture("https://fixture.example", "one", "old"))?;
    assert!(first.set_active(&old)?);
    store.0.lock().unwrap().fail_after_write = true;
    let replacement = fixture("https://fixture.example", "one", "new");
    assert!(first.remember(&replacement).is_err());
    let reopened = catalog(&root, &store);
    assert_eq!(reopened.index()?.active, Some(old.clone()));
    assert_eq!(reopened.load(&old)?.unwrap().token, "old");
    store.0.lock().unwrap().fail_after_write = false;
    let new = reopened.remember(&replacement)?;
    assert_ne!(old, new);
    assert_eq!(old.account_key(), new.account_key());
    assert_eq!(first.forget(&old)?, SessionRemoval::Stale);
    assert!(!first.set_active(&old)?);
    assert!(first.load(&old)?.is_none());
    assert_eq!(first.load(&new)?.unwrap().token, "new");
    assert_eq!(first.index()?.active, Some(new));
    assert_eq!(store.0.lock().unwrap().sessions.len(), 1);
    Ok(())
}

#[test]
fn interrupted_migration_survives_consumption_and_never_reimports() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    {
        let mut state = store.0.lock().unwrap();
        state.legacy = Some(fixture("https://fixture.example/chat", "one", "borrowed"));
        state.fail_after_write = true;
    }
    let first = catalog(&root, &store);
    assert!(first.migrate_legacy().is_err());
    assert!(first.index()?.profiles.is_empty());
    assert!(store.0.lock().unwrap().legacy.is_some());
    {
        let mut state = store.0.lock().unwrap();
        state.fail_after_write = false;
        state.fail_after_consume = true;
    }
    assert!(first.migrate_legacy().is_err());
    assert!(first.index()?.profiles.is_empty());
    assert!(store.0.lock().unwrap().legacy.is_none());
    store.0.lock().unwrap().fail_after_consume = false;
    let reopened = catalog(&root, &store);
    reopened.migrate_legacy()?;
    reopened.migrate_legacy()?;
    let index = reopened.index()?;
    let active = index.active.unwrap();
    assert_eq!(index.profiles, vec![active.clone()]);
    assert!(!reopened.load(&active)?.unwrap().login_session);

    store.0.lock().unwrap().fail_delete = true;
    assert_eq!(reopened.forget(&active)?, SessionRemoval::CleanupPending);
    assert!(reopened.index()?.active.is_none());
    assert!(reopened.load(&active)?.is_none());
    {
        let mut state = store.0.lock().unwrap();
        state.legacy = Some(fixture("https://fixture.example/chat", "one", "legacy"));
        state.fail_delete = false;
    }
    first.migrate_legacy()?;
    first.retry_cleanup()?;
    assert!(first.index()?.profiles.is_empty());
    assert!(store.0.lock().unwrap().sessions.is_empty());
    Ok(())
}

#[test]
fn changed_legacy_record_is_preserved_and_imported_on_retry() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let first = catalog(&root, &store);
    {
        let mut state = store.0.lock().unwrap();
        state.legacy = Some(fixture("https://one.example", "one", "old"));
        state.fail_after_write = true;
    }
    assert!(first.migrate_legacy().is_err());
    {
        let mut state = store.0.lock().unwrap();
        state.legacy = Some(SavedSession {
            login_session: true,
            ..fixture("https://two.example", "two", "new")
        });
        state.fail_after_write = false;
    }
    let reopened = catalog(&root, &store);
    reopened.migrate_legacy()?;
    let index = reopened.index()?;
    let active = index.active.unwrap();
    assert_eq!(index.profiles, vec![active.clone()]);
    let imported = reopened.load(&active)?.unwrap();
    assert_eq!(imported.server, "https://two.example");
    assert_eq!(imported.token, "new");
    assert!(imported.login_session);
    let state = store.0.lock().unwrap();
    assert!(state.legacy.is_none());
    assert_eq!(state.sessions.len(), 1);
    Ok(())
}

#[test]
fn unavailable_store_does_not_create_a_disk_fallback() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let catalog = catalog(&root, &store);
    store.0.lock().unwrap().unavailable = true;
    assert!(matches!(
        catalog.migrate_legacy(),
        Err(Error::CredentialStoreUnavailable)
    ));
    assert!(!catalog.root.join(INDEX).exists());
    store.0.lock().unwrap().unavailable = false;
    catalog.migrate_legacy()?;
    let record = fixture("https://fixture.example", "one", "token");
    let saved = catalog.remember(&record)?;
    catalog.set_active(&saved)?;
    store.0.lock().unwrap().unavailable = true;
    assert!(matches!(
        catalog.load(&saved),
        Err(Error::CredentialStoreUnavailable)
    ));
    assert!(catalog.remember(&record).is_err());
    assert_eq!(catalog.index()?.active, Some(saved));
    Ok(())
}

#[test]
fn concurrent_writers_share_disk_state_and_scoped_forget() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let a = catalog(&root, &store);
    let b = catalog(&root, &store);
    a.migrate_legacy()?;
    let barrier = Barrier::new(2);
    let (first, second) = std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            barrier.wait();
            a.remember(&fixture("https://fixture.example", "one", "a"))
        });
        let second = scope.spawn(|| {
            barrier.wait();
            b.remember(&fixture("https://fixture.example", "two", "b"))
        });
        (first.join().unwrap(), second.join().unwrap())
    });
    let first = first?;
    let second = second?;
    assert_eq!(a.index()?.profiles.len(), 2);
    assert!(a.set_active(&second)?);
    assert_eq!(b.forget(&first)?, SessionRemoval::Removed);
    assert_eq!(a.index()?.profiles, vec![second.clone()]);
    assert_eq!(a.index()?.active, Some(second.clone()));
    assert_eq!(a.load(&second)?.unwrap().token, "b");
    Ok(())
}

#[test]
fn retired_and_interrupted_secrets_do_not_block_other_writes() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let catalog = catalog(&root, &store);
    catalog.migrate_legacy()?;
    let a = fixture("https://one.example", "a", "old-a");
    let h1 = catalog.remember(&a)?;
    store.0.lock().unwrap().fail_delete = true;
    assert_eq!(catalog.forget(&h1)?, SessionRemoval::CleanupPending);
    let b = fixture("https://two.example", "b", "b-token");
    store.0.lock().unwrap().fail_after_write = true;
    assert!(catalog.remember(&b).is_err());
    store.0.lock().unwrap().fail_after_write = false;
    let h2 = catalog.remember(&a)?;
    let hb = catalog.remember(&b)?;
    assert_ne!(h1, h2);
    let hc = catalog.remember(&fixture("https://two.example", "b", "replacement"))?;
    assert_eq!(catalog.index()?.profiles, vec![h2.clone(), hc.clone()]);
    assert!(catalog.load(&hb)?.is_none());
    assert_eq!(store.0.lock().unwrap().sessions.len(), 5);
    store.0.lock().unwrap().fail_delete = false;
    catalog.retry_cleanup()?;
    assert_eq!(store.0.lock().unwrap().sessions.len(), 2);
    assert_eq!(catalog.load(&h2)?.unwrap().token, "old-a");
    assert_eq!(catalog.load(&hc)?.unwrap().token, "replacement");
    Ok(())
}

#[test]
fn only_permanent_legacy_corruption_can_be_skipped() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let first = catalog(&root, &store);
    {
        let mut state = store.0.lock().unwrap();
        state.unavailable = true;
        state.legacy = Some(fixture("https://legacy.example", "old", "legacy-marker"));
    }
    assert!(matches!(
        first.skip_invalid_legacy(),
        Err(Error::CredentialStoreUnavailable)
    ));
    assert!(!first.root.join(INDEX).exists());
    store.0.lock().unwrap().unavailable = false;
    assert!(!first.skip_invalid_legacy()?);
    store.0.lock().unwrap().invalid_legacy = true;
    assert!(matches!(
        first.migrate_legacy(),
        Err(Error::InvalidSessionRecord)
    ));
    assert!(first.skip_invalid_legacy()?);
    let now = first.remember(&fixture("https://new.example", "new", "new-marker"))?;
    store.0.lock().unwrap().invalid_legacy = false;
    let reopened = catalog(&root, &store);
    reopened.migrate_legacy()?;
    assert_eq!(reopened.index()?.profiles, vec![now.clone()]);
    assert!(!reopened.skip_invalid_legacy()?);
    assert_eq!(reopened.load(&now)?.unwrap().token, "new-marker");
    assert_eq!(
        store.0.lock().unwrap().legacy.as_ref().unwrap().token,
        "legacy-marker"
    );
    Ok(())
}

fn fail_next_sync(catalog: &SessionCatalog) {
    catalog
        .fail_sync_after_rename
        .store(1, std::sync::atomic::Ordering::SeqCst);
}

#[test]
fn forget_retry_recovers_post_rename_error_and_keeps_local_state() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let first = catalog(&root, &store);
    first.migrate_legacy()?;
    let record = fixture("https://one.example", "a", "token");
    let h1 = first.remember(&record)?;
    let mut local = first
        .open_local_state(&h1, &record.server, &record.user_id)?
        .unwrap();
    local.set_draft("room", None, "keep after expiry")?;
    record_pending(&mut local, "pending-after-expiry")?;
    fail_next_sync(&first);
    assert!(first.forget(&h1).is_err());
    assert!(store.0.lock().unwrap().sessions.contains_key(&h1));
    let reopened = catalog(&root, &store);
    let h2 = reopened.remember(&record)?;
    assert_eq!(reopened.forget(&h1)?, SessionRemoval::Removed);
    assert_eq!(
        reopened.sign_out(&h1, &record.server, &record.user_id)?,
        SessionRemoval::Stale
    );
    let local = reopened
        .open_local_state(&h2, &record.server, &record.user_id)?
        .unwrap();
    assert_eq!(local.try_draft("room", None)?, "keep after expiry");
    assert_eq!(
        local.pending_send("room", None)?.unwrap().pending_id,
        "pending-after-expiry"
    );
    assert!(reopened.load(&h2)?.is_some());
    Ok(())
}

fn record_pending(local: &mut LocalState, id: &str) -> Result<()> {
    local.record_send(&crate::PendingSend {
        pending_id: id.to_owned(),
        channel_id: "room".to_owned(),
        root_id: None,
        body: "outbox body".to_owned(),
        file_ids: vec![],
    })
}

#[test]
fn replacement_wins_over_delayed_sign_out() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let first = catalog(&root, &store);
    first.migrate_legacy()?;
    let record = fixture("https://one.example", "a", "token");
    let h1 = first.remember(&record)?;
    let mut old = first
        .open_local_state(&h1, &record.server, &record.user_id)?
        .unwrap();
    old.set_draft("room", None, "original draft")?;
    let second = catalog(&root, &store);
    let h2 = second.remember(&record)?;
    let mut current = second
        .open_local_state(&h2, &record.server, &record.user_id)?
        .unwrap();
    assert_eq!(current.try_draft("room", None)?, "original draft");
    current.set_draft("room", None, "new writer")?;
    record_pending(&mut current, "h2-pending")?;
    assert!(
        first
            .open_local_state(&h1, &record.server, &record.user_id)?
            .is_none()
    );
    assert_eq!(
        first.sign_out(&h1, &record.server, &record.user_id)?,
        SessionRemoval::Stale
    );
    assert_eq!(
        first.sign_out(&h2, &record.server, "another-user")?,
        SessionRemoval::Stale
    );
    assert!(matches!(
        old.erase_account(),
        Err(Error::SessionSignOutRequired)
    ));
    assert_eq!(current.try_draft("room", None)?, "new writer");
    assert_eq!(
        current.pending_send("room", None)?.unwrap().pending_id,
        "h2-pending"
    );
    Ok(())
}

#[test]
fn journaled_sign_out_retires_old_drafts_before_reauth() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let first = catalog(&root, &store);
    first.migrate_legacy()?;
    let record = fixture("https://one.example", "a", "token");
    let h1 = first.remember(&record)?;
    let mut old = first
        .open_local_state(&h1, &record.server, &record.user_id)?
        .unwrap();
    old.set_draft("room", None, "old draft")?;
    record_pending(&mut old, "h1-pending")?;
    fail_next_sync(&first);
    assert!(
        first
            .sign_out(&h1, &record.server, &record.user_id)
            .is_err()
    );
    assert_eq!(old.try_draft("room", None)?, "old draft");

    let reopened = catalog(&root, &store);
    let h2 = reopened.remember(&record)?;
    assert!(matches!(
        old.try_draft("room", None),
        Err(Error::AccountErased)
    ));
    let mut current = reopened
        .open_local_state(&h2, &record.server, &record.user_id)?
        .unwrap();
    assert!(current.try_draft("room", None)?.is_empty());
    assert!(current.pending_send("room", None)?.is_none());
    current.set_draft("room", None, "keep")?;
    record_pending(&mut current, "h2-pending")?;
    assert_eq!(
        first.sign_out(&h1, &record.server, &record.user_id)?,
        SessionRemoval::Removed
    );
    assert_eq!(current.try_draft("room", None)?, "keep");
    assert_eq!(
        current.pending_send("room", None)?.unwrap().pending_id,
        "h2-pending"
    );
    Ok(())
}

#[test]
fn explicit_sign_out_receipt_distinguishes_reauth_from_a_new_login_after_io_failure() -> Result<()>
{
    use std::sync::atomic::Ordering::SeqCst;

    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let first = catalog(&root, &store);
    let observer = catalog(&root, &store);
    first.migrate_legacy()?;
    let a = fixture("https://a.example", "same-user", "token-a");
    let b = fixture("https://b.example", "same-user", "token-b");
    let historical = first.remember(&a)?;
    assert_eq!(
        first.sign_out(&historical, &a.server, &a.user_id)?,
        SessionRemoval::Removed
    );
    let a1 = first.remember(&a)?;
    let b1 = first.remember(&b)?;
    assert!(first.set_active(&a1)?);
    let mut a_work = first.open_local_state(&a1, &a.server, &a.user_id)?.unwrap();
    a_work.set_draft("room", None, "draft across replacement")?;
    record_pending(&mut a_work, "a1-pending")?;
    let mut b_work = observer
        .open_local_state(&b1, &b.server, &b.user_id)?
        .unwrap();
    b_work.set_draft("room", None, "independent draft")?;
    let explicit_receipts = || -> Result<Vec<SessionHandle>> {
        let (_lock, index) = observer.read()?;
        Ok(index
            .removed
            .into_iter()
            .filter(|receipt| receipt.sign_out && receipt.handle.account == a1.account)
            .map(|receipt| receipt.handle)
            .collect())
    };
    let continuity = first.continuity(&a1)?.unwrap();
    let before = explicit_receipts()?;
    assert_eq!(before, [historical]);
    let revision = first.index()?.active_revision;

    let replacement = fixture(&a.server, &a.user_id, "token-a2");
    first.fail_replace_before_rename.store(2, SeqCst);
    assert!(matches!(
        first.replace_selected_after_reauth(&replacement, &a1, revision),
        Err(Error::DraftIo(_))
    ));
    assert_eq!(observer.index()?.active.as_ref(), Some(&a1));
    assert!(observer.confirms_continuity(&continuity, &a1)?);
    assert_eq!(explicit_receipts()?, before);

    first.fail_sync_after_rename.store(2, SeqCst);
    first.fail_sync_retry.store(true, SeqCst);
    let a2 = match first.replace_selected_after_reauth(&replacement, &a1, revision) {
        Err(Error::SessionCommitUncertain { handle }) => handle,
        outcome => panic!("expected an uncertain replacement, got {outcome:?}"),
    };
    assert_eq!(observer.index()?.active.as_ref(), Some(&a2));
    assert!(observer.confirms_continuity(&continuity, &a2)?);
    assert_eq!(explicit_receipts()?, before);
    assert_eq!(first.forget(&a1)?, SessionRemoval::Stale);
    assert_eq!(
        first.sign_out(&a1, &a.server, &a.user_id)?,
        SessionRemoval::Stale
    );
    let a2_work = observer
        .open_local_state(&a2, &a.server, &a.user_id)?
        .unwrap();
    assert_eq!(a2_work.try_draft("room", None)?, "draft across replacement");
    assert_eq!(a2_work.pending_sends()?[0].pending_id, "a1-pending");

    first.fail_replace_before_rename.store(1, SeqCst);
    assert!(matches!(
        first.sign_out(&a2, &a.server, &a.user_id),
        Err(Error::DraftIo(_))
    ));
    assert_eq!(observer.index()?.active.as_ref(), Some(&a2));
    assert!(observer.confirms_continuity(&continuity, &a2)?);
    assert_eq!(explicit_receipts()?, before);
    assert_eq!(a2_work.try_draft("room", None)?, "draft across replacement");

    fail_next_sync(&first);
    assert!(first.sign_out(&a2, &a.server, &a.user_id).is_err());
    let committed = explicit_receipts()?;
    assert_eq!(committed.as_slice(), [before[0].clone(), a2.clone()]);
    assert!(observer.index()?.active.is_none());
    assert!(!observer.confirms_continuity(&continuity, &a2)?);
    // Unlink is journaled but the draft directory has not been erased yet.
    assert_eq!(a2_work.try_draft("room", None)?, "draft across replacement");

    let a3 = observer.remember(&fixture(&a.server, &a.user_id, "token-a3"))?;
    let mut a3_work = observer
        .open_local_state(&a3, &a.server, &a.user_id)?
        .unwrap();
    assert!(a3_work.try_draft("room", None)?.is_empty());
    assert!(a3_work.pending_sends()?.is_empty());
    a3_work.set_draft("room", None, "new login draft")?;
    assert_eq!(
        first.sign_out(&a2, &a.server, &a.user_id)?,
        SessionRemoval::Removed
    );
    assert_eq!(a3_work.try_draft("room", None)?, "new login draft");
    observer.retry_cleanup()?;
    assert_eq!(explicit_receipts()?, committed);
    assert!(!observer.confirms_continuity(&continuity, &a3)?);
    assert_eq!(b_work.try_draft("room", None)?, "independent draft");
    Ok(())
}

#[test]
fn continuity_captured_at_writer_open_survives_catalog_read_failure_until_sign_out() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let first = catalog(&root, &store);
    let observer = catalog(&root, &store);
    first.migrate_legacy()?;
    let record = fixture("https://a.example", "same-user", "token-a");
    let a1 = first.remember(&record)?;
    assert!(
        first
            .open_local_state_with_continuity(&a1, "https://b.example", &record.user_id)?
            .is_none()
    );
    let (mut writer, continuity) = first
        .open_local_state_with_continuity(&a1, &record.server, &record.user_id)?
        .unwrap();
    writer.set_draft("room", None, "draft before expiry")?;

    // Fault the catalog read during expiry, leaving the open writer usable.
    let index = observer.root.join(INDEX);
    let saved_index = observer.root.join("fixture-hidden-index");
    fs::rename(&index, &saved_index)?;
    fs::create_dir(&index)?;
    assert!(matches!(observer.continuity(&a1), Err(Error::DraftIo(_))));
    assert!(matches!(
        observer.confirms_continuity(&continuity, &a1),
        Err(Error::DraftIo(_))
    ));
    writer.set_draft("room", None, "last draft at expiry")?;

    fs::remove_dir(&index)?;
    fs::rename(&saved_index, &index)?;
    assert_eq!(observer.forget(&a1)?, SessionRemoval::Removed);
    assert!(
        first
            .open_local_state_with_continuity(&a1, &record.server, &record.user_id)?
            .is_none()
    );
    let a2 = observer.remember(&record)?;
    assert!(observer.confirms_continuity(&continuity, &a2)?);
    let (current, _) = observer
        .open_local_state_with_continuity(&a2, &record.server, &record.user_id)?
        .unwrap();
    assert_eq!(current.try_draft("room", None)?, "last draft at expiry");
    assert!(matches!(
        writer.try_draft("room", None),
        Err(Error::AccountErased)
    ));

    assert_eq!(
        observer.sign_out(&a2, &record.server, &record.user_id)?,
        SessionRemoval::Removed
    );
    let a3 = observer.remember(&record)?;
    assert!(!first.confirms_continuity(&continuity, &a3)?);
    let (new_login, new_continuity) = observer
        .open_local_state_with_continuity(&a3, &record.server, &record.user_id)?
        .unwrap();
    assert!(new_login.try_draft("room", None)?.is_empty());
    assert!(first.confirms_continuity(&new_continuity, &a3)?);
    Ok(())
}

#[test]
fn continuity_allows_forget_but_rejects_an_upgraded_sign_out() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let first = catalog(&root, &store);
    let observer = catalog(&root, &store);
    first.migrate_legacy()?;
    let a = fixture("https://a.example", "same-user", "token-a");
    let a1 = first.remember(&a)?;
    let continuity = first.continuity(&a1)?.unwrap();

    assert_eq!(first.forget(&a1)?, SessionRemoval::Removed);
    assert!(observer.continuity(&a1)?.is_none());
    assert!(!observer.confirms_continuity(&continuity, &a1)?);
    let a2 = observer.remember(&a)?;
    observer.retry_cleanup()?;
    assert!(first.confirms_continuity(&continuity, &a2)?);

    assert_eq!(observer.forget(&a2)?, SessionRemoval::Removed);
    assert_eq!(
        first.sign_out(&a2, &a.server, &a.user_id)?,
        SessionRemoval::Removed
    );
    let a3 = observer.remember(&a)?;
    observer.retry_cleanup()?;
    assert!(!first.confirms_continuity(&continuity, &a3)?);
    assert!(first.confirms_continuity(&observer.continuity(&a3)?.unwrap(), &a3)?);
    Ok(())
}

#[test]
fn continuity_is_scoped_to_account_and_catalog_and_requires_a_readable_index() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let first = catalog(&root, &store);
    first.migrate_legacy()?;
    let a = fixture("https://a.example", "same-user", "token-a");
    let b = fixture("https://b.example", "same-user", "token-b");
    let a1 = first.remember(&a)?;
    let b1 = first.remember(&b)?;
    let continuity = first.continuity(&a1)?.unwrap();
    assert!(!first.confirms_continuity(&continuity, &b1)?);
    assert_eq!(
        first.sign_out(&b1, &b.server, &b.user_id)?,
        SessionRemoval::Removed
    );
    assert!(first.confirms_continuity(&continuity, &a1)?);

    let other_root = tempfile::tempdir()?;
    let other_store = Fake::default();
    let other = catalog(&other_root, &other_store);
    other.migrate_legacy()?;
    let another_a = other.remember(&a)?;
    assert!(!other.confirms_continuity(&continuity, &another_a)?);

    fs::write(first.root.join(INDEX), b"{")?;
    assert!(matches!(
        first.continuity(&a1),
        Err(Error::InvalidSessionRecord)
    ));
    assert!(matches!(
        first.confirms_continuity(&continuity, &a1),
        Err(Error::InvalidSessionRecord)
    ));
    Ok(())
}

#[test]
fn forget_can_be_upgraded_to_sign_out_only_before_any_newer_generation() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let first = catalog(&root, &store);
    first.migrate_legacy()?;
    let record = fixture("https://one.example", "a", "token");
    let h1 = first.remember(&record)?;
    let mut old = first
        .open_local_state(&h1, &record.server, &record.user_id)?
        .unwrap();
    old.set_draft("room", None, "first draft")?;
    record_pending(&mut old, "first-pending")?;
    assert_eq!(first.forget(&h1)?, SessionRemoval::Removed);
    assert_eq!(old.try_draft("room", None)?, "first draft");
    let reopened = catalog(&root, &store);
    assert_eq!(
        reopened.sign_out(&h1, &record.server, &record.user_id)?,
        SessionRemoval::Removed
    );
    assert!(matches!(
        old.pending_send("room", None),
        Err(Error::AccountErased)
    ));

    let h2 = reopened.remember(&record)?;
    let mut before = reopened
        .open_local_state(&h2, &record.server, &record.user_id)?
        .unwrap();
    assert_eq!(reopened.forget(&h2)?, SessionRemoval::Removed);
    let h3 = first.remember(&record)?;
    let mut latest = first
        .open_local_state(&h3, &record.server, &record.user_id)?
        .unwrap();
    latest.set_draft("room", None, "latest draft")?;
    record_pending(&mut latest, "latest-pending")?;
    assert_eq!(
        first.sign_out(&h2, &record.server, &record.user_id)?,
        SessionRemoval::Stale
    );
    assert_eq!(reopened.forget(&h3)?, SessionRemoval::Removed);
    assert_eq!(
        first.sign_out(&h2, &record.server, &record.user_id)?,
        SessionRemoval::Stale
    );
    assert_eq!(
        first.sign_out(&h1, &record.server, &record.user_id)?,
        SessionRemoval::Removed
    );
    assert_eq!(latest.try_draft("room", None)?, "latest draft");
    assert_eq!(
        latest.pending_send("room", None)?.unwrap().pending_id,
        "latest-pending"
    );
    assert!(matches!(
        before.erase_account(),
        Err(Error::SessionSignOutRequired)
    ));
    Ok(())
}

#[test]
fn damaged_draft_marker_cannot_keep_account_resumable() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let first = catalog(&root, &store);
    first.migrate_legacy()?;
    let a = fixture("https://one.example", "a", "a-token");
    let b = fixture("https://one.example", "b", "b-token");
    let ha = first.remember(&a)?;
    let hb = first.remember(&b)?;
    first.set_active(&ha)?;
    let mut state_a = first.open_local_state(&ha, &a.server, &a.user_id)?.unwrap();
    let mut state_b = first.open_local_state(&hb, &b.server, &b.user_id)?.unwrap();
    state_a.set_draft("room", None, "old A")?;
    state_b.set_draft("room", None, "B")?;
    record_pending(&mut state_a, "a-pending")?;
    record_pending(&mut state_b, "b-pending")?;

    // Make the marker undecodable and obstruct the first directory move.
    fs::write(state_a.directory.join(".generation"), [255])?;
    let tombstone = state_a.directory.with_file_name(format!(
        ".erased-{}",
        state_a.directory.file_name().unwrap().to_str().unwrap()
    ));
    fs::create_dir(&tombstone)?;
    fs::write(tombstone.join("obstruction"), b"fixture")?;
    assert_eq!(
        first.sign_out(&ha, &a.server, &a.user_id)?,
        SessionRemoval::CleanupPending
    );
    let reopened = catalog(&root, &store);
    assert!(reopened.load(&ha)?.is_none());
    assert!(reopened.index()?.active.is_none());
    assert!(reopened.remember(&a).is_err());
    assert_eq!(reopened.index()?.profiles, vec![hb.clone()]);
    // Independent B operations do not have to wait for A's cleanup.
    assert_eq!(state_b.try_draft("room", None)?, "B");
    assert_eq!(
        state_b.pending_send("room", None)?.unwrap().pending_id,
        "b-pending"
    );
    let hb2 = reopened.remember(&b)?;
    assert_ne!(hb, hb2);
    assert!(matches!(
        state_b.try_draft("room", None),
        Err(Error::AccountErased)
    ));
    let state_b = reopened
        .open_local_state(&hb2, &b.server, &b.user_id)?
        .unwrap();
    assert_eq!(state_b.try_draft("room", None)?, "B");
    assert_eq!(
        state_b.pending_send("room", None)?.unwrap().pending_id,
        "b-pending"
    );

    fs::remove_dir_all(tombstone)?;
    let ha2 = reopened.remember(&a)?;
    let mut new_a = reopened
        .open_local_state(&ha2, &a.server, &a.user_id)?
        .unwrap();
    assert!(new_a.try_draft("room", None)?.is_empty());
    assert!(new_a.pending_send("room", None)?.is_none());
    new_a.set_draft("room", None, "new A")?;
    assert_eq!(
        first.sign_out(&ha, &a.server, &a.user_id)?,
        SessionRemoval::Removed
    );
    assert_eq!(new_a.try_draft("room", None)?, "new A");
    assert!(reopened.load(&hb2)?.is_some());
    Ok(())
}

#[test]
fn remember_retries_final_sync_or_returns_exact_recovery_handle() -> Result<()> {
    use std::sync::atomic::Ordering::SeqCst;
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let first = catalog(&root, &store);
    first.migrate_legacy()?;
    let a = fixture("https://one.example", "a", "old");
    let old = first.remember(&a)?;
    first.set_active(&old)?;

    first.fail_sync_after_rename.store(2, SeqCst);
    let replacement = fixture(&a.server, &a.user_id, "replacement");
    let safe = first.remember(&replacement)?;
    assert_ne!(old, safe);
    assert_eq!(first.index()?.active, Some(safe.clone()));
    let mut previous_writer = first
        .open_local_state(&safe, &a.server, &a.user_id)?
        .unwrap();
    previous_writer.set_draft("room", None, "draft across uncertain publication")?;
    record_pending(&mut previous_writer, "pending-across-publication")?;

    first.fail_sync_after_rename.store(2, SeqCst);
    first.fail_sync_retry.store(true, SeqCst);
    let last = fixture(&a.server, &a.user_id, "uncertain");
    let uncertain = match first.remember(&last) {
        Err(Error::SessionCommitUncertain { handle }) => handle,
        _ => panic!("expected the handle of the uncertain publication"),
    };
    assert_ne!(safe, uncertain);
    assert!(store.0.lock().unwrap().sessions.contains_key(&safe));
    let reopened = catalog(&root, &store);
    assert_eq!(reopened.index()?.active, Some(uncertain.clone()));
    assert_eq!(reopened.load(&uncertain)?.unwrap().token, "uncertain");
    assert!(
        reopened
            .open_local_state(&safe, &a.server, &a.user_id)?
            .is_none()
    );
    assert!(matches!(
        previous_writer.try_draft("room", None),
        Err(Error::AccountErased)
    ));
    let writer = reopened
        .open_local_state(&uncertain, &a.server, &a.user_id)?
        .unwrap();
    assert_eq!(
        writer.try_draft("room", None)?,
        "draft across uncertain publication"
    );
    assert_eq!(
        writer.pending_send("room", None)?.unwrap().pending_id,
        "pending-across-publication"
    );
    assert_eq!(
        reopened.sign_out(&uncertain, &a.server, &a.user_id)?,
        SessionRemoval::Removed
    );
    assert!(reopened.index()?.active.is_none());
    assert!(reopened.load(&uncertain)?.is_none());
    reopened.retry_cleanup()?;
    assert!(store.0.lock().unwrap().sessions.is_empty());
    Ok(())
}

#[test]
fn session_only_with_unknown_v1_persists_drafts_and_never_resumes() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let record = fixture("https://one.example/chat", "a", "new-in-memory-only");
    {
        let mut state = store.0.lock().unwrap();
        state.legacy = Some(fixture(&record.server, &record.user_id, "secret-old-v1"));
        state.unavailable = true;
    }
    let first = catalog(&root, &store);
    assert!(matches!(
        first.migrate_legacy(),
        Err(Error::CredentialStoreUnavailable)
    ));
    let h1 = first.begin_session_only(&record.server, &record.user_id, None)?;
    let mut local = first
        .open_session_only_local_state(&h1, &record.server, &record.user_id)?
        .unwrap();
    local.set_draft("room", None, "offline draft")?;
    record_pending(&mut local, "offline-pending")?;
    let reopened = catalog(&root, &store);
    assert!(reopened.index()?.profiles.is_empty());
    assert!(reopened.index()?.active.is_none());
    assert!(
        reopened
            .open_session_only_local_state(&h1, &record.server, "b")?
            .is_none()
    );
    let index = fs::read_to_string(first.root.join(INDEX))?;
    assert!(!index.contains(&record.server));
    assert!(!index.contains("secret-old-v1"));
    assert!(!index.contains(&record.token));

    // Fresh authentication after restart claims the previous local work.
    let h2 = reopened.begin_session_only(&record.server, &record.user_id, None)?;
    assert!(matches!(
        local.set_draft("room", None, "late writer"),
        Err(Error::AccountErased)
    ));
    let local = reopened
        .open_session_only_local_state(&h2, &record.server, &record.user_id)?
        .unwrap();
    assert_eq!(local.try_draft("room", None)?, "offline draft");
    assert_eq!(
        local.pending_send("room", None)?.unwrap().pending_id,
        "offline-pending"
    );
    assert_eq!(
        first.sign_out_session_only(&h1, &record.server, &record.user_id)?,
        SessionRemoval::Stale
    );
    assert_eq!(
        reopened.sign_out_session_only(&h2, &record.server, &record.user_id)?,
        SessionRemoval::CleanupPending
    );
    assert!(matches!(
        local.try_draft("room", None),
        Err(Error::AccountErased)
    ));
    assert!(
        reopened
            .open_session_only_local_state(&h2, &record.server, &record.user_id)?
            .is_none()
    );

    assert_eq!(
        reopened.sign_out_session_only(&h2, &record.server, &record.user_id)?,
        SessionRemoval::CleanupPending
    );
    store.0.lock().unwrap().unavailable = false;
    assert_eq!(
        reopened.sign_out_session_only(&h2, &record.server, &record.user_id)?,
        SessionRemoval::Removed
    );
    assert!(store.0.lock().unwrap().legacy.is_none());
    reopened.migrate_legacy()?;
    let index = reopened.index()?;
    assert!(index.profiles.is_empty() && index.active.is_none());
    Ok(())
}

#[test]
fn same_account_v1_waits_for_explicit_promotion_and_old_writer_is_fenced() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let record = fixture("https://one.example", "a", "fresh-token");
    store.0.lock().unwrap().legacy = Some(fixture(&record.server, &record.user_id, "old-v1"));
    let first = catalog(&root, &store);
    let temp = first.begin_session_only(&record.server, &record.user_id, None)?;
    let mut local = first
        .open_session_only_local_state(&temp, &record.server, &record.user_id)?
        .unwrap();
    local.set_draft("room", None, "carry over")?;
    record_pending(&mut local, "carry-outbox")?;
    assert!(matches!(
        first.migrate_legacy(),
        Err(Error::SessionScopeConflict { remembered: None })
    ));
    assert!(first.index()?.profiles.is_empty());
    assert!(store.0.lock().unwrap().legacy.is_some());
    assert!(matches!(
        first.remember(&record),
        Err(Error::SessionScopeConflict { remembered: None })
    ));
    store.0.lock().unwrap().fail_after_write = true;
    assert!(first.remember_session_only(&temp, &record).is_err());
    assert!(first.index()?.profiles.is_empty());
    first.retry_cleanup()?;
    assert_eq!(
        store.0.lock().unwrap().legacy.as_ref().unwrap().token,
        "old-v1"
    );
    assert_eq!(local.try_draft("room", None)?, "carry over");
    store.0.lock().unwrap().fail_after_write = false;
    let remembered = first.remember_session_only(&temp, &record)?;
    assert_ne!(first.index()?.active, Some(remembered.clone()));
    assert_eq!(first.load(&remembered)?.unwrap().token, "fresh-token");
    assert!(
        first
            .open_session_only_local_state(&temp, &record.server, &record.user_id)?
            .is_none()
    );
    assert!(matches!(
        local.try_draft("room", None),
        Err(Error::AccountErased)
    ));
    let current = first
        .open_local_state(&remembered, &record.server, &record.user_id)?
        .unwrap();
    assert_eq!(current.try_draft("room", None)?, "carry over");
    assert_eq!(
        current.pending_send("room", None)?.unwrap().pending_id,
        "carry-outbox"
    );
    assert_eq!(
        first.sign_out_session_only(&temp, &record.server, &record.user_id)?,
        SessionRemoval::Stale
    );
    first.retry_cleanup()?;
    assert!(store.0.lock().unwrap().legacy.is_none());
    assert_eq!(first.index()?.profiles, vec![remembered]);
    Ok(())
}

#[test]
fn different_v1_account_is_imported_without_selection_after_session_only_sign_out() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let record = fixture("https://one.example", "a", "temporary-a");
    store.0.lock().unwrap().legacy = Some(fixture(&record.server, "b", "old-v1-b"));
    let first = catalog(&root, &store);
    let temp = first.begin_session_only(&record.server, &record.user_id, None)?;
    assert_eq!(
        first.sign_out_session_only(&temp, &record.server, &record.user_id)?,
        SessionRemoval::CleanupPending
    );
    first.migrate_legacy()?;
    let reopened = catalog(&root, &store);
    let index = reopened.index()?;
    assert!(index.active.is_none());
    assert_eq!(index.profiles.len(), 1);
    let imported = &index.profiles[0];
    let saved = reopened.load(imported)?.unwrap();
    assert_eq!(saved.server, record.server);
    assert_eq!(saved.user_id, "b");
    assert_eq!(saved.token, "old-v1-b");
    assert!(store.0.lock().unwrap().legacy.is_none());
    assert!(reopened.set_active(imported)?);
    assert_eq!(reopened.index()?.active.as_ref(), Some(imported));
    Ok(())
}

#[test]
fn unavailable_replacement_needs_explicit_exact_remembered_handle() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let first = catalog(&root, &store);
    first.migrate_legacy()?;
    let record = fixture("https://one.example", "a", "keychain-token");
    let stale = first.remember(&record)?;
    let existing = first.remember(&record)?;
    first.set_active(&existing)?;
    let mut local = first
        .open_local_state(&existing, &record.server, &record.user_id)?
        .unwrap();
    local.set_draft("room", None, "keep")?;
    record_pending(&mut local, "keep-outbox")?;
    store.0.lock().unwrap().unavailable = true;
    assert!(matches!(
        first.remember(&record),
        Err(Error::CredentialStoreUnavailable)
    ));
    for expected in [None, Some(&stale)] {
        assert!(matches!(
            first.begin_session_only(&record.server, &record.user_id, expected),
            Err(Error::SessionScopeConflict { remembered: Some(handle) }) if handle == existing
        ));
    }
    assert_eq!(first.index()?.active, Some(existing.clone()));
    assert_eq!(local.try_draft("room", None)?, "keep");

    let temp = first.begin_session_only(&record.server, &record.user_id, Some(&existing))?;
    assert!(first.index()?.active.is_none());
    assert!(first.load(&existing)?.is_none());
    assert!(matches!(
        local.try_draft("room", None),
        Err(Error::AccountErased)
    ));
    assert_eq!(
        first.sign_out(&existing, &record.server, &record.user_id)?,
        SessionRemoval::Stale
    );
    let temp_local = first
        .open_session_only_local_state(&temp, &record.server, &record.user_id)?
        .unwrap();
    assert_eq!(temp_local.try_draft("room", None)?, "keep");
    assert_eq!(
        temp_local.pending_send("room", None)?.unwrap().pending_id,
        "keep-outbox"
    );
    assert_eq!(
        first.sign_out_session_only(&temp, &record.server, &record.user_id)?,
        SessionRemoval::CleanupPending
    );
    store.0.lock().unwrap().unavailable = false;
    first.retry_cleanup()?;
    assert!(store.0.lock().unwrap().sessions.is_empty());
    assert!(first.index()?.profiles.is_empty());
    Ok(())
}

#[test]
fn explicit_session_only_exit_suppresses_interrupted_v1_import() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let record = fixture("https://one.example", "a", "local-only");
    {
        let mut state = store.0.lock().unwrap();
        state.fail_after_consume = true;
        state.legacy = Some(fixture(&record.server, &record.user_id, "staged-v1"));
    }
    let first = catalog(&root, &store);
    assert!(first.migrate_legacy().is_err());
    assert!(store.0.lock().unwrap().legacy.is_none());
    assert_eq!(store.0.lock().unwrap().sessions.len(), 1);
    let temp = first.begin_session_only(&record.server, &record.user_id, None)?;
    let mut local = first
        .open_session_only_local_state(&temp, &record.server, &record.user_id)?
        .unwrap();
    local.set_draft("room", None, "temporary")?;
    assert_eq!(
        first.sign_out_session_only(&temp, &record.server, &record.user_id)?,
        SessionRemoval::CleanupPending
    );

    let reopened = catalog(&root, &store);
    store.0.lock().unwrap().fail_delete = true;
    assert_eq!(
        reopened.sign_out_session_only(&temp, &record.server, &record.user_id)?,
        SessionRemoval::CleanupPending
    );
    store.0.lock().unwrap().fail_delete = false;
    assert_eq!(
        reopened.sign_out_session_only(&temp, &record.server, &record.user_id)?,
        SessionRemoval::Removed
    );
    assert!(reopened.index()?.profiles.is_empty());
    assert!(store.0.lock().unwrap().sessions.is_empty());
    assert!(matches!(
        local.try_draft("room", None),
        Err(Error::AccountErased)
    ));
    Ok(())
}

#[path = "writer_tests.rs"]
mod writer_tests;

#[test]
fn temporary_activation_clears_only_the_observed_selection() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let first = catalog(&root, &store);
    first.migrate_legacy()?;
    let b = fixture("https://fixture.example", "b", "b-secret");
    let c = fixture(&b.server, "c", "c-secret");
    let hb = first.remember(&b)?;
    let hc = first.remember(&c)?;
    first.set_active(&hb)?;
    let mut drafts = first.open_local_state(&hb, &b.server, &b.user_id)?.unwrap();
    drafts.set_draft("room", None, "B text")?;
    record_pending(&mut drafts, "b-pending")?;
    let before = first.index()?;
    let temporary = first.begin_session_only(&b.server, "a", None)?;
    assert_eq!(first.index()?.active, Some(hb.clone()));

    let second = catalog(&root, &store);
    second.set_active(&hc)?;
    assert!(!first.clear_active_if(&temporary, before.active.as_ref(), before.active_revision)?);
    assert_eq!(second.index()?.active, Some(hc));
    second.set_active(&hb)?;
    assert!(!first.clear_active_if(&temporary, before.active.as_ref(), before.active_revision)?);
    let before = second.index()?;
    assert!(first.clear_active_if(&temporary, before.active.as_ref(), before.active_revision)?);
    let cleared_revision = first.index()?.active_revision;
    assert!(first.clear_active_if(&temporary, before.active.as_ref(), before.active_revision)?);
    assert_eq!(first.index()?.active_revision, cleared_revision);
    let reopened = catalog(&root, &store);
    assert!(reopened.index()?.active.is_none());
    assert!(reopened.index()?.profiles.contains(&hb));
    assert_eq!(reopened.load(&hb)?.unwrap().token, "b-secret");
    assert_eq!(drafts.try_draft("room", None)?, "B text");
    assert_eq!(
        drafts.pending_send("room", None)?.unwrap().pending_id,
        "b-pending"
    );

    let observed = reopened.index()?;
    let newer = second.begin_session_only(&b.server, "a", None)?;
    assert!(!reopened.clear_active_if(
        &temporary,
        observed.active.as_ref(),
        observed.active_revision
    )?);
    assert!(reopened.clear_active_if(
        &newer,
        observed.active.as_ref(),
        observed.active_revision
    )?);
    Ok(())
}

#[test]
fn verified_manual_login_promotes_prior_temporary_work_after_reopen() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let a = fixture("https://fixture.example", "a", "new-a-token");
    let b = fixture(&a.server, "b", "b-token");
    let first = catalog(&root, &store);
    first.migrate_legacy()?;
    let hb = first.remember(&b)?;
    let temp = first.begin_session_only(&a.server, &a.user_id, None)?;
    let mut before = first
        .open_session_only_local_state(&temp, &a.server, &a.user_id)?
        .unwrap();
    before.set_draft("room", None, "A kept draft")?;
    record_pending(&mut before, "a-pending")?;
    drop(first);

    let reopened = catalog(&root, &store);
    let selected = reopened.remember_manual_login(&a)?.unwrap();
    assert!(
        reopened
            .open_session_only_local_state(&temp, &a.server, &a.user_id)?
            .is_none()
    );
    assert!(matches!(
        before.try_draft("room", None),
        Err(Error::AccountErased)
    ));
    let after = reopened
        .open_local_state(&selected, &a.server, &a.user_id)?
        .unwrap();
    assert_eq!(after.try_draft("room", None)?, "A kept draft");
    assert_eq!(
        after.pending_send("room", None)?.unwrap().pending_id,
        "a-pending"
    );
    assert_eq!(reopened.load(&selected)?.unwrap().token, "new-a-token");
    assert_eq!(reopened.load(&hb)?.unwrap().token, "b-token");
    Ok(())
}

#[test]
fn manual_login_distinguishes_credential_write_denial_from_uncertain_commit() -> Result<()> {
    use std::sync::atomic::Ordering::SeqCst;
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let a = fixture("https://fixture.example", "a", "new-a-token");
    let first = catalog(&root, &store);
    first.migrate_legacy()?;

    store.0.lock().unwrap().fail_after_write = true;
    assert!(first.remember_manual_login(&a)?.is_none());
    assert!(first.index()?.profiles.is_empty());
    let temp = first.begin_session_only(&a.server, &a.user_id, None)?;
    let mut drafts = first
        .open_session_only_local_state(&temp, &a.server, &a.user_id)?
        .unwrap();
    drafts.set_draft("room", None, "temporary draft")?;

    store.0.lock().unwrap().fail_after_write = false;
    first.fail_replace_before_rename.store(1, SeqCst);
    assert!(matches!(
        first.remember_manual_login(&a),
        Err(Error::DraftIo(_))
    ));
    assert_eq!(drafts.try_draft("room", None)?, "temporary draft");

    store.0.lock().unwrap().fail_readback = true;
    assert!(matches!(
        first.remember_manual_login(&a),
        Err(Error::CredentialStoreAccessFailed)
    ));
    store.0.lock().unwrap().fail_readback = false;
    assert_eq!(drafts.try_draft("room", None)?, "temporary draft");

    first.fail_sync_after_rename.store(2, SeqCst);
    first.fail_sync_retry.store(true, SeqCst);
    let selected = match first.remember_manual_login(&a) {
        Err(Error::SessionCommitUncertain { handle }) => handle,
        _ => panic!("expected uncertain publication"),
    };
    let reopened = catalog(&root, &store);
    assert_eq!(reopened.index()?.profiles, vec![selected.clone()]);
    assert_eq!(
        reopened
            .open_local_state(&selected, &a.server, &a.user_id)?
            .unwrap()
            .try_draft("room", None)?,
        "temporary draft"
    );
    Ok(())
}

#[test]
fn legacy_write_denial_allows_manual_session_only_without_consuming_v1() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let legacy = fixture("https://fixture.example", "a", "legacy-token");
    let verified = fixture(&legacy.server, &legacy.user_id, "verified-token");
    let mut before = LocalState::open_at(root.path(), &legacy.server, &legacy.user_id)?;
    before.set_draft("room", None, "legacy draft")?;
    record_pending(&mut before, "legacy-pending")?;
    drop(before);
    {
        let mut state = store.0.lock().unwrap();
        state.legacy = Some(legacy);
        state.fail_after_write = true;
    }

    let first = catalog(&root, &store);
    assert!(first.remember_manual_login(&verified)?.is_none());
    assert_eq!(
        store.0.lock().unwrap().legacy.as_ref().unwrap().token,
        "legacy-token"
    );
    let temporary = first.begin_session_only(&verified.server, &verified.user_id, None)?;
    let reopened = catalog(&root, &store);
    let snapshot = reopened.index()?;
    assert!(snapshot.active.is_none());
    assert!(snapshot.profiles.is_empty());
    let drafts = reopened
        .open_session_only_local_state(&temporary, &verified.server, &verified.user_id)?
        .unwrap();
    assert_eq!(drafts.try_draft("room", None)?, "legacy draft");
    assert_eq!(
        drafts.pending_send("room", None)?.unwrap().pending_id,
        "legacy-pending"
    );

    store.0.lock().unwrap().fail_after_write = false;
    assert!(matches!(
        reopened.migrate_legacy(),
        Err(Error::SessionScopeConflict { remembered: None })
    ));
    assert!(store.0.lock().unwrap().legacy.is_some());
    let promoted = reopened.remember_manual_login(&verified)?.unwrap();
    assert_eq!(reopened.load(&promoted)?.unwrap().token, "verified-token");
    assert_eq!(
        reopened
            .open_local_state(&promoted, &verified.server, &verified.user_id)?
            .unwrap()
            .try_draft("room", None)?,
        "legacy draft"
    );
    Ok(())
}

#[test]
fn temporary_activation_reconciles_only_its_own_clear_after_sync_error() -> Result<()> {
    use std::sync::atomic::Ordering::SeqCst;

    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let first = catalog(&root, &store);
    first.migrate_legacy()?;
    let b = fixture("https://fixture.example", "b", "b-token");
    let c = fixture(&b.server, "c", "c-token");
    let hb = first.remember(&b)?;
    let hc = first.remember(&c)?;
    first.set_active(&hb)?;
    let snapshot = first.index()?;
    let a = first.begin_session_only(&b.server, "a", None)?;
    let other = first.begin_session_only(&b.server, "other", None)?;
    let retry = |catalog: &SessionCatalog, binding: &SessionOnlyHandle| {
        catalog.clear_active_if(binding, snapshot.active.as_ref(), snapshot.active_revision)
    };

    first.fail_sync_after_rename.store(1, SeqCst);
    assert!(matches!(retry(&first, &a), Err(Error::DraftIo(_))));

    let reopened = catalog(&root, &store);
    assert!(reopened.index()?.active.is_none());
    assert!(!retry(&reopened, &other)?);
    assert!(!reopened.clear_active_if(&a, Some(&hc), snapshot.active_revision)?);
    assert!(retry(&reopened, &a)?);
    assert_eq!(
        reopened.index()?.active_revision,
        snapshot.active_revision + 1
    );
    assert_eq!(reopened.load(&hb)?.unwrap().token, "b-token");

    reopened.set_active(&hc)?;
    assert!(!retry(&first, &a)?);
    assert_eq!(first.index()?.active.as_ref(), Some(&hc));

    let before_forget = reopened.index()?;
    reopened.forget(&hc)?;
    assert!(first.index()?.active.is_none());
    assert!(!first.clear_active_if(
        &a,
        before_forget.active.as_ref(),
        before_forget.active_revision
    )?);
    Ok(())
}

#[test]
fn retrying_temporary_sign_out_preserves_unrelated_legacy_account() -> Result<()> {
    check_temporary_sign_out_with_unrelated_legacy(|_, _| Ok(()))
}

#[test]
fn startup_before_temporary_sign_out_retry_does_not_select_legacy_neighbor() -> Result<()> {
    check_temporary_sign_out_with_unrelated_legacy(|root, store| {
        let startup = catalog(root, store);
        startup.migrate_legacy()?;
        assert!(startup.index()?.active.is_none());
        Ok(())
    })
}

#[test]
fn startup_recovers_interrupted_sign_out_import_without_selecting_neighbor() -> Result<()> {
    use std::sync::atomic::Ordering::SeqCst;

    check_temporary_sign_out_with_unrelated_legacy(|root, store| {
        let startup = catalog(root, store);
        // The first rename journals B. Fail the second after B's V1 credential
        // has been consumed and before B is published in the catalog.
        startup.fail_replace_before_rename.store(2, SeqCst);
        assert!(matches!(startup.migrate_legacy(), Err(Error::DraftIo(_))));
        assert!(store.0.lock().unwrap().legacy.is_none());
        assert!(startup.index()?.profiles.is_empty());
        let recovering = catalog(root, store);
        recovering.migrate_legacy()?;
        assert!(recovering.index()?.active.is_none());
        Ok(())
    })
}

fn check_temporary_sign_out_with_unrelated_legacy(
    before_retry: impl FnOnce(&tempfile::TempDir, &Fake) -> Result<()>,
) -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let a = fixture("https://a.example", "same-user", "verified-a");
    let b = fixture("https://b.example", "same-user", "legacy-b");
    let mut drafts_b = LocalState::open_at(root.path(), &b.server, &b.user_id)?;
    drafts_b.set_draft("room", None, "B draft")?;
    record_pending(&mut drafts_b, "b-pending")?;
    {
        let mut state = store.0.lock().unwrap();
        state.legacy = Some(copy(&b));
        state.unavailable = true;
    }

    let first = catalog(&root, &store);
    let temporary = first.begin_session_only(&a.server, &a.user_id, None)?;
    assert_eq!(
        first.sign_out_session_only(&temporary, &a.server, &a.user_id)?,
        SessionRemoval::CleanupPending
    );
    store.0.lock().unwrap().unavailable = false;
    before_retry(&root, &store)?;
    let reopened = catalog(&root, &store);
    assert_eq!(
        reopened.sign_out_session_only(&temporary, &a.server, &a.user_id)?,
        SessionRemoval::Removed
    );
    let index = reopened.index()?;
    assert!(index.active.is_none());
    let [hb] = index.profiles.as_slice() else {
        panic!("expected only the unrelated legacy account");
    };
    assert_eq!(reopened.load(hb)?.unwrap().token, b.token);
    assert!(store.0.lock().unwrap().legacy.is_none());
    let drafts_b = reopened
        .open_local_state(hb, &b.server, &b.user_id)?
        .unwrap();
    assert_eq!(drafts_b.try_draft("room", None)?, "B draft");
    assert_eq!(
        drafts_b.pending_send("room", None)?.unwrap().pending_id,
        "b-pending"
    );
    assert!(reopened.remember_manual_login(&a)?.is_some());
    Ok(())
}

#[test]
fn conditional_selection_fences_aba_and_replaced_target_across_catalog_instances() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Fake::default();
    let first = catalog(&root, &store);
    first.migrate_legacy()?;
    let a = fixture("https://a.example", "same-user", "token-a");
    let b = fixture("https://b.example", "same-user", "token-b");
    let ha = first.remember(&a)?;
    let hb = first.remember(&b)?;
    first.set_active(&ha)?;
    let before = first.index()?;
    let other = catalog(&root, &store);
    assert!(other.set_active_if(&hb, before.active.as_ref(), before.active_revision)?);
    let selected_b = other.index()?;
    assert_eq!(selected_b.active.as_ref(), Some(&hb));
    assert!(first.set_active_if(&ha, selected_b.active.as_ref(), selected_b.active_revision)?);
    assert!(!other.set_active_if(&hb, before.active.as_ref(), before.active_revision)?);

    let back = first.index()?;
    let hb2 = other.remember(&fixture(&b.server, &b.user_id, "new-b-token"))?;
    assert!(!first.set_active_if(&hb, back.active.as_ref(), back.active_revision)?);
    assert_eq!(first.index()?.active.as_ref(), Some(&ha));
    assert_eq!(first.index()?.active_revision, back.active_revision);
    assert!(first.set_active_if(&hb2, back.active.as_ref(), back.active_revision)?);
    assert_eq!(first.index()?.active.as_ref(), Some(&hb2));
    assert_eq!(other.load(&ha)?.unwrap().token, "token-a");
    Ok(())
}

#[path = "retained_restore_tests.rs"]
mod retained_restore;
