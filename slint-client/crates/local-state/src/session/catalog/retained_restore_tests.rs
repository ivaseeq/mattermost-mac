use super::*;
use crate::{PendingSend, drafts::attachment_path};

#[test]
fn retained_restore_checks_text_attachments_and_pending_at_the_exact_destination() -> Result<()> {
    let root = tempfile::tempdir()?;
    let credentials = Fake::default();
    let catalog = catalog(&root, &credentials);
    catalog.migrate_legacy()?;
    let a = fixture("https://a.example", "same-user", "token-a");
    let handle = catalog.remember(&a)?;
    assert!(catalog.set_active(&handle)?);
    let (mut state, continuity) = catalog
        .open_local_state_with_continuity(&handle, &a.server, &a.user_id)?
        .unwrap();
    let revision = catalog.index()?.active_revision;

    let channel = DraftAddress {
        room_id: "room".into(),
        root_id: None,
    };
    let reply = DraftAddress {
        room_id: "room".into(),
        root_id: Some("root".into()),
    };
    let attachment_only = DraftAddress {
        room_id: "files".into(),
        root_id: None,
    };
    let pending = PendingSend {
        pending_id: "pending-1".into(),
        channel_id: "outbox".into(),
        root_id: None,
        body: "submitted body".into(),
        file_ids: Vec::new(),
    };
    let pending_address = DraftAddress {
        room_id: pending.channel_id.clone(),
        root_id: None,
    };
    state.set_draft(&channel.room_id, None, "  ")?;
    let attachments = vec!["file1".into()];
    state.set_draft_file_ids(&attachment_only.room_id, None, &[], &attachments)?;
    state.record_send(&pending)?;

    for address in [&channel, &attachment_only, &pending_address] {
        assert_eq!(
            catalog.restore_retained_draft(
                &continuity,
                &handle,
                revision,
                &state,
                address,
                "held"
            )?,
            RetainedDraftRestore::DraftOccupied
        );
    }

    let text = "Сохранённый ответ\nsecond line";
    for outcome in [
        RetainedDraftRestore::Restored,
        RetainedDraftRestore::DraftOccupied,
    ] {
        assert_eq!(
            catalog.restore_retained_draft(&continuity, &handle, revision, &state, &reply, text)?,
            outcome
        );
    }
    let fresh = catalog
        .open_local_state(&handle, &a.server, &a.user_id)?
        .unwrap();
    assert_eq!(
        fresh.draft_with_pending_send(&reply.room_id, reply.root_id.as_deref())?,
        (text.into(), Vec::new(), None)
    );
    assert!(
        fresh
            .list_drafts()?
            .iter()
            .any(|entry| entry.address == reply)
    );
    assert_eq!(fresh.try_draft(&channel.room_id, None)?, "  ");
    assert_eq!(
        fresh.draft_with_pending_send(&attachment_only.room_id, None)?,
        (String::new(), attachments, None)
    );
    assert_eq!(
        fresh.draft_with_pending_send(&pending_address.room_id, None)?,
        (String::new(), Vec::new(), Some(pending))
    );
    Ok(())
}

#[test]
fn retained_restore_rejects_stale_selection_writer_and_explicit_sign_out() -> Result<()> {
    let root = tempfile::tempdir()?;
    let credentials = Fake::default();
    let first = catalog(&root, &credentials);
    let peer = catalog(&root, &credentials);
    first.migrate_legacy()?;
    let a = fixture("https://a.example", "same-user", "token-a");
    let b = fixture("https://b.example", "same-user", "token-b");
    let a1 = first.remember(&a)?;
    let (a_writer, continuity) = first
        .open_local_state_with_continuity(&a1, &a.server, &a.user_id)?
        .unwrap();
    let b_handle = peer.remember(&b)?;
    let (mut b_writer, b_continuity) = peer
        .open_local_state_with_continuity(&b_handle, &b.server, &b.user_id)?
        .unwrap();
    let target = DraftAddress {
        room_id: "same-room".into(),
        root_id: None,
    };
    b_writer.set_draft(&target.room_id, None, "B survives")?;
    assert!(peer.set_active(&a1)?);
    let visit1 = first.index()?.active_revision;
    assert!(peer.set_active(&b_handle)?);
    assert_eq!(
        first.restore_retained_draft(&continuity, &a1, visit1, &a_writer, &target, "held A")?,
        RetainedDraftRestore::Stale
    );
    assert!(peer.set_active(&a1)?);
    assert_eq!(
        first.restore_retained_draft(&continuity, &a1, visit1, &a_writer, &target, "held A")?,
        RetainedDraftRestore::Stale
    );
    let visit2 = first.index()?.active_revision;
    let unbound = LocalState::open_at(root.path(), &a.server, &a.user_id)?;
    for (proof, state) in [
        (&continuity, &b_writer),
        (&b_continuity, &a_writer),
        (&continuity, &unbound),
    ] {
        assert_eq!(
            first.restore_retained_draft(proof, &a1, visit2, state, &target, "held A")?,
            RetainedDraftRestore::Stale
        );
    }
    assert!(a_writer.try_draft(&target.room_id, None)?.is_empty());

    assert_eq!(peer.forget(&a1)?, SessionRemoval::Removed);
    let a2 = peer.remember(&a)?;
    assert!(peer.set_active(&a2)?);
    let visit3 = first.index()?.active_revision;
    assert_eq!(
        first.restore_retained_draft(&continuity, &a2, visit3, &a_writer, &target, "held A")?,
        RetainedDraftRestore::Stale
    );
    let current = peer.open_local_state(&a2, &a.server, &a.user_id)?.unwrap();
    assert_eq!(
        first.restore_retained_draft(&continuity, &a2, visit3, &current, &target, "held A")?,
        RetainedDraftRestore::Restored
    );

    assert_eq!(
        peer.sign_out(&a2, &a.server, &a.user_id)?,
        SessionRemoval::Removed
    );
    let a3 = peer.remember(&a)?;
    assert!(peer.set_active(&a3)?);
    let current = peer.open_local_state(&a3, &a.server, &a.user_id)?.unwrap();
    assert_eq!(
        first.restore_retained_draft(
            &continuity,
            &a3,
            first.index()?.active_revision,
            &current,
            &target,
            "held A",
        )?,
        RetainedDraftRestore::Stale
    );
    assert!(current.try_draft(&target.room_id, None)?.is_empty());
    assert_eq!(b_writer.try_draft(&target.room_id, None)?, "B survives");
    Ok(())
}

#[test]
fn retained_restore_fails_closed_on_catalog_and_draft_errors() -> Result<()> {
    let root = tempfile::tempdir()?;
    let credentials = Fake::default();
    let catalog = catalog(&root, &credentials);
    catalog.migrate_legacy()?;
    let a = fixture("https://a.example", "user", "token");
    let handle = catalog.remember(&a)?;
    assert!(catalog.set_active(&handle)?);
    let (state, continuity) = catalog
        .open_local_state_with_continuity(&handle, &a.server, &a.user_id)?
        .unwrap();
    let address = DraftAddress {
        room_id: "room".into(),
        root_id: None,
    };
    let revision = catalog.index()?.active_revision;
    let restore =
        || catalog.restore_retained_draft(&continuity, &handle, revision, &state, &address, "held");

    let index = catalog.root.join(INDEX);
    let original = fs::read(&index)?;
    fs::write(&index, b"unreadable index")?;
    assert!(matches!(restore(), Err(Error::InvalidSessionRecord)));
    assert!(state.try_draft(&address.room_id, None)?.is_empty());
    fs::write(&index, original)?;

    let path = state.path(&address.room_id, None)?;
    let attachments = attachment_path(&path)?;
    fs::write(&attachments, b"invalid attachments")?;
    assert!(matches!(restore(), Err(Error::InvalidLocalRecord)));
    assert!(state.try_draft(&address.room_id, None)?.is_empty());
    assert_eq!(fs::read(&attachments)?, b"invalid attachments");
    fs::remove_file(attachments)?;

    fs::write(&path, [0xff])?;
    assert!(matches!(restore(), Err(Error::InvalidLocalRecord)));
    assert_eq!(fs::read(&path)?, [0xff]);
    fs::remove_file(path)?;

    let marker = state.directory.join(".generation");
    fs::write(marker, "another draft generation")?;
    assert_eq!(restore()?, RetainedDraftRestore::Stale);
    assert!(matches!(
        state.try_draft(&address.room_id, None),
        Err(Error::AccountErased)
    ));
    assert!(!state.path(&address.room_id, None)?.exists());
    Ok(())
}

#[test]
fn retained_restore_allows_only_one_contending_write() -> Result<()> {
    let root = tempfile::tempdir()?;
    let credentials = Fake::default();
    let first = catalog(&root, &credentials);
    let peer = catalog(&root, &credentials);
    first.migrate_legacy()?;
    let account = fixture("https://a.example", "user", "token");
    let handle = first.remember(&account)?;
    assert!(first.set_active(&handle)?);
    let (state, continuity) = first
        .open_local_state_with_continuity(&handle, &account.server, &account.user_id)?
        .unwrap();
    let other_state = peer
        .open_local_state(&handle, &account.server, &account.user_id)?
        .unwrap();
    let revision = first.index()?.active_revision;
    let address = DraftAddress {
        room_id: "room".into(),
        root_id: Some("root".into()),
    };
    let ready = Barrier::new(2);
    let restore = |catalog: &SessionCatalog, state: &LocalState, text: &str| {
        ready.wait();
        catalog.restore_retained_draft(&continuity, &handle, revision, state, &address, text)
    };
    let (left, right) = std::thread::scope(|scope| {
        let left = scope.spawn(|| restore(&first, &state, "first held text"));
        let right = restore(&peer, &other_state, "second held text");
        (left.join().unwrap(), right)
    });
    let text = match (left?, right?) {
        (RetainedDraftRestore::Restored, RetainedDraftRestore::DraftOccupied) => "first held text",
        (RetainedDraftRestore::DraftOccupied, RetainedDraftRestore::Restored) => "second held text",
        outcomes => panic!("expected exactly one restore: {outcomes:?}"),
    };
    assert_eq!(
        state.draft_with_pending_send(&address.room_id, address.root_id.as_deref())?,
        (text.into(), Vec::new(), None)
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn retained_restore_identity_failure_leaves_the_target_unpublished() -> Result<()> {
    use crate::draft_index::FAIL_NEXT_RESTORE_IDENTITY_READ;

    let root = tempfile::tempdir()?;
    let credentials = Fake::default();
    let catalog = catalog(&root, &credentials);
    catalog.migrate_legacy()?;
    let account = fixture("https://a.example", "user", "token");
    let handle = catalog.remember(&account)?;
    assert!(catalog.set_active(&handle)?);
    let (state, continuity) = catalog
        .open_local_state_with_continuity(&handle, &account.server, &account.user_id)?
        .unwrap();
    let revision = catalog.index()?.active_revision;
    let address = DraftAddress {
        room_id: "room".into(),
        root_id: None,
    };
    let path = state.path(&address.room_id, None)?;
    let restore =
        || catalog.restore_retained_draft(&continuity, &handle, revision, &state, &address, "held");
    FAIL_NEXT_RESTORE_IDENTITY_READ.with(|failure| {
        assert!(failure.replace(Some(state.directory.clone())).is_none());
    });
    assert!(matches!(restore(), Err(Error::DraftIo(error))
        if error.to_string() == "fixture restore identity read failed"));
    assert!(!path.try_exists()?);
    assert_eq!(restore()?, RetainedDraftRestore::Restored);
    assert_eq!(state.try_draft(&address.room_id, None)?, "held");
    Ok(())
}

#[cfg(unix)]
#[test]
fn retained_restore_post_rename_sync_failure_keeps_published_and_newer_text() -> Result<()> {
    use crate::drafts::FAIL_NEXT_DIRECTORY_SYNC;
    use std::os::unix::fs::MetadataExt;

    let root = tempfile::tempdir()?;
    let credentials = Fake::default();
    let first = catalog(&root, &credentials);
    let peer = catalog(&root, &credentials);
    first.migrate_legacy()?;
    let account = fixture("https://a.example", "user", "token");
    let handle = first.remember(&account)?;
    assert!(first.set_active(&handle)?);
    let (state, continuity) = first
        .open_local_state_with_continuity(&handle, &account.server, &account.user_id)?
        .unwrap();
    let mut other = peer
        .open_local_state(&handle, &account.server, &account.user_id)?
        .unwrap();
    let revision = first.index()?.active_revision;
    let held = "retained\ntext";

    let fail_next_sync = || {
        FAIL_NEXT_DIRECTORY_SYNC.with(|failure| {
            assert!(failure.replace(Some(state.directory.clone())).is_none());
        });
    };
    for (room, newer) in [
        ("unchanged", None),
        ("changed", Some("newer edit")),
        ("same-bytes-new-file", Some(held)),
    ] {
        let address = DraftAddress {
            room_id: room.into(),
            root_id: Some("root".into()),
        };
        let thread = address.root_id.as_deref();
        let path = state.path(room, thread)?;
        assert!(!path.try_exists()?);
        fail_next_sync();
        let restore =
            || first.restore_retained_draft(&continuity, &handle, revision, &state, &address, held);
        let RetainedDraftRestore::SyncUnconfirmed(receipt) = restore()? else {
            panic!("expected a receipt for the published draft");
        };
        assert_eq!(fs::read_to_string(&path)?, held);

        if let Some(newer) = newer {
            other.set_draft(room, thread, "intervening edit")?;
            other.set_draft(room, thread, newer)?;
        }
        let expected = newer.unwrap_or(held);
        let inode = fs::metadata(&path)?.ino();
        let confirm = || first.confirm_retained_restore(&continuity, &state, &receipt);
        if newer.is_none() {
            fail_next_sync();
            assert_eq!(
                confirm()?,
                RetainedDraftRestore::SyncUnconfirmed(receipt.clone())
            );
            assert_eq!(confirm()?, RetainedDraftRestore::Restored);
            assert_eq!(confirm()?, RetainedDraftRestore::Restored);
        } else {
            assert_eq!(confirm()?, RetainedDraftRestore::DraftOccupied);
        }
        assert_eq!(restore()?, RetainedDraftRestore::DraftOccupied);
        assert_eq!(fs::metadata(&path)?.ino(), inode);
        assert_eq!(other.try_draft(room, thread)?, expected);
        if newer.is_none() {
            let files = vec!["newfile".into()];
            other.set_draft_file_ids(room, thread, &[], &files)?;
            assert_eq!(confirm()?, RetainedDraftRestore::DraftOccupied);
            assert_eq!(
                other.draft_with_pending_send(room, thread)?,
                (held.into(), files, None)
            );
        }
    }

    let address = DraftAddress {
        room_id: "selection".into(),
        root_id: None,
    };
    fail_next_sync();
    let RetainedDraftRestore::SyncUnconfirmed(receipt) =
        first.restore_retained_draft(&continuity, &handle, revision, &state, &address, held)?
    else {
        panic!("expected an unconfirmed restore");
    };
    let confirm = || first.confirm_retained_restore(&continuity, &state, &receipt);
    let index_path = first.root.join(INDEX);
    let original = fs::read(&index_path)?;
    fs::write(&index_path, b"invalid index")?;
    assert!(matches!(confirm(), Err(Error::InvalidSessionRecord)));
    fs::write(&index_path, original)?;
    let b = peer.remember(&fixture("https://b.example", "user", "token"))?;
    assert!(peer.set_active(&b)?);
    assert_eq!(confirm()?, RetainedDraftRestore::Stale);
    assert!(peer.set_active(&handle)?);
    assert_eq!(confirm()?, RetainedDraftRestore::Stale);
    let replacement = peer.remember(&account)?;
    assert_ne!(replacement, handle);
    let current = peer
        .open_local_state(&replacement, &account.server, &account.user_id)?
        .unwrap();
    assert_eq!(
        first.confirm_retained_restore(&continuity, &current, &receipt)?,
        RetainedDraftRestore::Stale
    );
    assert_eq!(current.try_draft(&address.room_id, None)?, held);
    Ok(())
}
