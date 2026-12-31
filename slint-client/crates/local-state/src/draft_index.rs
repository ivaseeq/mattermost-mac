use crate::{
    Error, LocalState, Result, SessionHandle,
    drafts::{DestinationState, attachment_path, persist_file, storage_key, sync_directory},
};
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    fs::{self, File, Metadata},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};
use tempfile::NamedTempFile;

const PREFIX: &str = ".draft-address-v1-";
const MAX_ADDRESS_BYTES: u64 = 1024;

/// Address only. Recheck current channel and thread access before opening it.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct DraftAddress {
    pub room_id: String,
    pub root_id: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DraftListEntry {
    pub address: DraftAddress,
    pub has_pending_send: bool,
}

/// Result of an explicit request to restore text to an empty editor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RetainedDraftRestore {
    Restored,
    DraftOccupied,
    Stale,
    SyncUnconfirmed(RetainedRestoreReceipt),
}

/// Identifies the published file whose directory sync has yet to be confirmed.
#[derive(Clone, Eq, PartialEq)]
pub struct RetainedRestoreReceipt {
    pub(crate) handle: SessionHandle,
    pub(crate) active_revision: u64,
    pub(crate) catalog_root: PathBuf,
    address: DraftAddress,
    generation: String,
    published: PublishedDraft,
    content_digest: String,
}

impl fmt::Debug for RetainedRestoreReceipt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RetainedRestoreReceipt")
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
struct PublishedDraft {
    // Keep the renamed file open so its identity cannot be reused after unlink.
    file: Arc<File>,
    version: FileRevision,
}

impl PartialEq for PublishedDraft {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.file, &other.file)
    }
}

impl Eq for PublishedDraft {}

/// Opaque and account-scoped observation for a single discard confirmation.
pub struct DraftDiscard {
    path: PathBuf,
    generation: String,
    revision: DraftRevision,
}

#[derive(Serialize, Deserialize)]
struct AddressRecord {
    address: DraftAddress,
    binding: String,
}

#[derive(PartialEq, Eq)]
struct DraftRevision {
    content: String,
    text: Option<FileRevision>,
    attachments: Option<FileRevision>,
}

#[derive(Clone, PartialEq, Eq)]
struct FileRevision {
    modified: SystemTime,
    created: Option<SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

impl FileRevision {
    fn matches_published_restore(&self, before_rename: &Self) -> bool {
        #[cfg(unix)]
        // Rename can update ctime. The open descriptor keeps the inode alive.
        return (self.identity.0, self.identity.1)
            == (before_rename.identity.0, before_rename.identity.1)
            && self.modified == before_rename.modified;
        #[cfg(not(unix))]
        {
            let _ = before_rename;
            false
        }
    }
}

impl LocalState {
    // The catalog lock must remain held through this compare-and-write.
    pub(crate) fn restore_empty_draft(
        &self,
        handle: &SessionHandle,
        active_revision: u64,
        catalog_root: &Path,
        address: &DraftAddress,
        text: &str,
    ) -> Result<RetainedDraftRestore> {
        let room = &address.room_id;
        let root = address.root_id.as_deref();
        validate_address(room, root)?;
        if text.is_empty() {
            return Err(Error::InvalidLocalRecord);
        }
        let path = self.path(room, root)?;
        let _lock = match self.lock_active() {
            Err(Error::AccountErased) => return Ok(RetainedDraftRestore::Stale),
            result => result?,
        };
        let (draft, attachments) = self.read_indexed_draft(&path)?;
        if !draft.draft.is_empty() || !attachments.is_empty() || draft.pending.is_some() {
            return Ok(RetainedDraftRestore::DraftOccupied);
        }
        // With no pending send this is the ordinary plain-text draft format.
        let mut pending = NamedTempFile::new_in(&self.directory)?;
        pending.write_all(text.as_bytes())?;
        pending.as_file().sync_all()?;
        // Only Unix can fail the directory sync. Capture the identity before
        // publication so a failed metadata read leaves the editor unchanged.
        let version = if cfg!(unix) {
            Some(restore_version_before_publish(
                pending.as_file(),
                &self.directory,
            )?)
        } else {
            None
        };
        let published = pending.persist(&path).map_err(|error| error.error)?;
        if let Err(error) = sync_directory(&self.directory) {
            return Ok(RetainedDraftRestore::SyncUnconfirmed(
                RetainedRestoreReceipt {
                    handle: handle.clone(),
                    active_revision,
                    catalog_root: catalog_root.to_owned(),
                    address: address.clone(),
                    generation: self.generation.clone(),
                    published: PublishedDraft {
                        file: Arc::new(published),
                        version: version.ok_or(error)?,
                    },
                    content_digest: storage_key("retained-restore-v1", [text]),
                },
            ));
        }
        self.index_draft_after_write(room, root, &path);
        Ok(RetainedDraftRestore::Restored)
    }

    pub(crate) fn confirm_empty_draft_restore(
        &self,
        receipt: &RetainedRestoreReceipt,
    ) -> Result<RetainedDraftRestore> {
        if self.generation != receipt.generation {
            return Ok(RetainedDraftRestore::Stale);
        }
        let _lock = match self.lock_active() {
            Err(Error::AccountErased) => return Ok(RetainedDraftRestore::Stale),
            result => result?,
        };
        let room = &receipt.address.room_id;
        let root = receipt.address.root_id.as_deref();
        let path = self.path(room, root)?;
        if !file_revision(&path)?
            .is_some_and(|version| version.matches_published_restore(&receipt.published.version))
        {
            return Ok(RetainedDraftRestore::DraftOccupied);
        }
        let (draft, attachments) = self.read_indexed_draft(&path)?;
        if draft.pending.is_some()
            || !attachments.is_empty()
            || storage_key("retained-restore-v1", [draft.draft.as_str()]) != receipt.content_digest
        {
            return Ok(RetainedDraftRestore::DraftOccupied);
        }
        if sync_directory(&self.directory).is_err() {
            return Ok(RetainedDraftRestore::SyncUnconfirmed(receipt.clone()));
        }
        self.index_draft_after_write(room, root, &path);
        Ok(RetainedDraftRestore::Restored)
    }

    /// List known addresses with readable editor content or a pending send.
    /// Address records are scoped to this account generation. Legacy hash-only
    /// drafts become discoverable when an authorized caller supplies the
    /// address. Entries contain only the address and pending status.
    pub fn list_drafts(&self) -> Result<Vec<DraftListEntry>> {
        let _lock = self.lock_active()?;
        let mut drafts = Vec::new();
        for entry in fs::read_dir(&self.directory)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(key) = name.to_str().and_then(|name| name.strip_prefix(PREFIX)) else {
                continue;
            };
            if !is_storage_key(key) {
                continue;
            }
            let path = self.directory.join(key);
            let candidate = (|| {
                let Some(address) = self.read_address(&path)? else {
                    return Ok(None);
                };
                let (state, ids) = self.read_indexed_draft(&path)?;
                let has_pending_send = state.pending.is_some();
                Ok(
                    (has_pending_send || has_editor_content(&state, &ids)).then_some(
                        DraftListEntry {
                            address,
                            has_pending_send,
                        },
                    ),
                )
            })();
            match candidate {
                Ok(Some(entry)) => drafts.push(entry),
                Ok(None) | Err(Error::InvalidLocalRecord) => {}
                Err(error) => return Err(error),
            }
        }
        drafts.sort_unstable_by(|first, second| first.address.cmp(&second.address));
        Ok(drafts)
    }

    /// Remember a known destination after the caller verifies its access.
    /// Backfills a legacy draft without changing its text or attachment files.
    pub fn remember_draft_destination(&self, room_id: &str, root_id: Option<&str>) -> Result<()> {
        validate_address(room_id, root_id)?;
        let path = self.path(room_id, root_id)?;
        let _lock = self.lock_active()?;
        let (state, ids) = self.read_indexed_draft(&path)?;
        if state.pending.is_some() || has_editor_content(&state, &ids) {
            match self.read_address(&path) {
                Ok(Some(_)) => return Ok(()),
                Ok(None) | Err(Error::InvalidLocalRecord) => {}
                Err(error) => return Err(error),
            }
            self.write_address(room_id, root_id, &path)?;
        }
        Ok(())
    }

    /// Capture what would be deleted after the caller verifies access and
    /// flushes the editor. Pending sends require their own flow.
    pub fn prepare_draft_discard(
        &self,
        room_id: &str,
        root_id: Option<&str>,
    ) -> Result<Option<DraftDiscard>> {
        validate_address(room_id, root_id)?;
        let path = self.path(room_id, root_id)?;
        let _lock = self.lock_active()?;
        Ok(self.discard_revision(&path)?.map(|revision| DraftDiscard {
            path,
            generation: self.generation.clone(),
            revision,
        }))
    }

    /// Discard only the observed draft. False means it has changed, cleared or
    /// belongs to a different account. A pending send always blocks deletion.
    /// The caller also needs to fence edits still queued in its editor.
    pub fn discard_draft(&mut self, confirmed: &DraftDiscard) -> Result<bool> {
        let _lock = self.lock_active()?;
        if confirmed.generation != self.generation
            || confirmed.path.parent() != Some(self.directory.as_path())
            || self.discard_revision(&confirmed.path)?.as_ref() != Some(&confirmed.revision)
        {
            return Ok(false);
        }
        self.write_draft_file_ids(&confirmed.path, &[])?;
        self.write_destination(&confirmed.path, &DestinationState::default())?;
        Ok(true)
    }

    // Called under the existing write lock. The compatibility files remain
    // the source of truth even if the optional address file cannot be saved.
    pub(crate) fn index_draft_after_write(&self, room: &str, root: Option<&str>, path: &Path) {
        if validate_address(room, root).is_ok()
            && fs::symlink_metadata(address_path(path))
                .is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
        {
            let _ = self.write_address(room, root, path);
        }
    }

    fn read_address(&self, draft: &Path) -> Result<Option<DraftAddress>> {
        let path = address_path(draft);
        if regular_file(&path)?.is_none() {
            return Ok(None);
        }
        let mut bytes = Vec::new();
        File::open(path)?
            .take(MAX_ADDRESS_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_ADDRESS_BYTES {
            return Err(Error::InvalidLocalRecord);
        }
        let record: AddressRecord =
            serde_json::from_slice(&bytes).map_err(|_| Error::InvalidLocalRecord)?;
        let address = record.address;
        let root = address.root_id.as_deref();
        if validate_address(&address.room_id, root).is_err()
            || self.path(&address.room_id, root)? != draft
            || record.binding != self.address_binding(draft)
        {
            return Err(Error::InvalidLocalRecord);
        }
        Ok(Some(address))
    }

    fn write_address(&self, room_id: &str, root_id: Option<&str>, draft: &Path) -> Result<()> {
        let record = AddressRecord {
            address: DraftAddress {
                room_id: room_id.into(),
                root_id: root_id.map(str::to_owned),
            },
            binding: self.address_binding(draft),
        };
        let mut pending = NamedTempFile::new_in(&self.directory)?;
        let bytes = serde_json::to_vec(&record).map_err(|_| Error::InvalidLocalRecord)?;
        pending.write_all(&bytes)?;
        persist_file(pending, &address_path(draft))?;
        sync_directory(&self.directory)
    }

    fn address_binding(&self, draft: &Path) -> String {
        storage_key(
            "draft-address-v1",
            [
                self.generation.as_str(),
                draft.file_name().unwrap().to_str().unwrap(),
            ],
        )
    }

    fn read_indexed_draft(&self, path: &Path) -> Result<(DestinationState, Vec<String>)> {
        regular_file(path)?;
        regular_file(&attachment_path(path)?)?;
        Ok((
            self.read_destination(path)?,
            self.read_draft_file_ids(path)?,
        ))
    }

    fn discard_revision(&self, path: &Path) -> Result<Option<DraftRevision>> {
        let (state, ids) = self.read_indexed_draft(path)?;
        if state.pending.is_some() {
            return Err(Error::PendingSendExists);
        }
        if !has_editor_content(&state, &ids) {
            return Ok(None);
        }
        Ok(Some(DraftRevision {
            content: storage_key(
                "draft-discard-v1",
                [state.draft.as_str()]
                    .into_iter()
                    .chain(ids.iter().map(String::as_str)),
            ),
            text: file_revision(path)?,
            attachments: file_revision(&attachment_path(path)?)?,
        }))
    }
}

fn address_path(draft: &Path) -> PathBuf {
    draft.with_file_name(format!(
        "{PREFIX}{}",
        draft.file_name().unwrap().to_string_lossy()
    ))
}

fn is_storage_key(key: &str) -> bool {
    key.len() == 64
        && key
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn validate_address(room: &str, root: Option<&str>) -> Result<()> {
    let valid = |id: &str| {
        !id.is_empty()
            && id.len() <= 128
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    };
    if valid(room) && root.is_none_or(valid) {
        Ok(())
    } else {
        Err(Error::InvalidScope)
    }
}

fn has_editor_content(state: &DestinationState, file_ids: &[String]) -> bool {
    !state.draft.trim().is_empty() || !file_ids.is_empty()
}

fn regular_file(path: &Path) -> Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(Some(metadata)),
        Ok(_) => Err(Error::InvalidLocalRecord),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn file_revision(path: &Path) -> Result<Option<FileRevision>> {
    let Some(metadata) = regular_file(path)? else {
        return Ok(None);
    };
    metadata_revision(metadata).map(Some)
}

fn metadata_revision(metadata: Metadata) -> Result<FileRevision> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    Ok(FileRevision {
        modified: metadata.modified()?,
        created: metadata.created().ok(),
        #[cfg(unix)]
        identity: (
            metadata.dev(),
            metadata.ino(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        ),
    })
}

#[cfg(all(test, unix))]
thread_local! {
    pub(crate) static FAIL_NEXT_RESTORE_IDENTITY_READ: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

fn restore_version_before_publish(file: &File, _directory: &Path) -> Result<FileRevision> {
    #[cfg(all(test, unix))]
    if FAIL_NEXT_RESTORE_IDENTITY_READ.with(|failure| {
        let mut failure = failure.borrow_mut();
        failure.as_deref() == Some(_directory) && failure.take().is_some()
    }) {
        return Err(io::Error::other("fixture restore identity read failed").into());
    }
    metadata_revision(file.metadata()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ConfirmedSend, PendingSend};

    const SERVER: &str = "https://fixture.example";
    const USER: &str = "author";

    fn pending_only() -> PendingSend {
        PendingSend {
            pending_id: "synthetic-attempt".into(),
            channel_id: "room".into(),
            root_id: Some("thread".into()),
            body: "original submitted text".into(),
            file_ids: Vec::new(),
        }
    }

    #[test]
    fn lists_unconfirmed_delivery_after_the_editor_is_cleared() {
        for confirm in [true, false] {
            let base = tempfile::tempdir().unwrap();
            let open = |server, user| LocalState::open_at(base.path(), server, user).unwrap();
            let mut state = open(SERVER, USER);
            let send = pending_only();
            let root = Some("thread");
            state.set_draft("room", root, &send.body).unwrap();
            let discard_before_send = state.prepare_draft_discard("room", root).unwrap().unwrap();
            state.record_draft_send(&send).unwrap();
            state.set_draft("room", root, "").unwrap();
            drop(state);

            let mut state = open(SERVER, USER);
            assert!(state.try_draft("room", root).unwrap().is_empty());
            assert!(state.draft_file_ids("room", root).unwrap().is_empty());
            assert_eq!(
                state.list_drafts().unwrap(),
                [DraftListEntry {
                    address: DraftAddress {
                        room_id: "room".into(),
                        root_id: Some("thread".into())
                    },
                    has_pending_send: true,
                }]
            );
            assert!(open(SERVER, "other-user").list_drafts().unwrap().is_empty());
            assert!(
                open("https://other.example", USER)
                    .list_drafts()
                    .unwrap()
                    .is_empty()
            );
            assert!(matches!(
                state.prepare_draft_discard("room", root),
                Err(Error::PendingSendExists)
            ));
            assert!(matches!(
                state.discard_draft(&discard_before_send),
                Err(Error::PendingSendExists)
            ));
            assert_eq!(
                state.pending_send("room", root).unwrap(),
                Some(send.clone())
            );

            if confirm {
                let completed = state
                    .confirm_send(ConfirmedSend {
                        server: SERVER,
                        user_id: USER,
                        channel_id: "room",
                        root_id: root,
                        pending_id: &send.pending_id,
                    })
                    .unwrap()
                    .unwrap();
                assert!(!completed.draft_cleared);
            } else {
                assert!(state.discard_send("room", root, &send.pending_id).unwrap());
            }
            assert!(state.pending_send("room", root).unwrap().is_none());
            assert!(open(SERVER, USER).list_drafts().unwrap().is_empty());
            assert!(state.prepare_draft_discard("room", root).unwrap().is_none());
        }
    }

    #[test]
    fn indexes_a_reservation_without_draft_content_and_backfills_a_known_legacy_address() {
        let base = tempfile::tempdir().unwrap();
        let mut state = LocalState::open_at(base.path(), SERVER, USER).unwrap();
        let send = pending_only();
        let root = Some("thread");
        // No draft write has created an index entry for this address.
        state.record_draft_send(&send).unwrap();
        assert_eq!(state.list_drafts().unwrap().len(), 1);
        let path = state.path("room", root).unwrap();
        let original = fs::read(&path).unwrap();
        fs::remove_file(address_path(&path)).unwrap();
        assert!(state.list_drafts().unwrap().is_empty());

        state.remember_draft_destination("room", root).unwrap();
        assert!(state.list_drafts().unwrap()[0].has_pending_send);
        assert_eq!(fs::read(path).unwrap(), original);
    }

    #[test]
    fn lists_only_known_current_drafts_across_reopen_and_legacy_writes() {
        let base = tempfile::tempdir().unwrap();
        let mut state = LocalState::open_at(base.path(), SERVER, USER).unwrap();
        let legacy = state.path("legacy", Some("thread")).unwrap();
        fs::write(&legacy, "old text").unwrap();
        state.set_draft("blank", None, "  ").unwrap();
        state
            .set_draft_file_ids("files", None, &[], &["localfile".into()])
            .unwrap();
        state.set_draft("expired", None, "draft").unwrap();
        fs::remove_file(state.path("expired", None).unwrap()).unwrap();
        assert_eq!(state.list_drafts().unwrap()[0].address.room_id, "files");
        assert_eq!(state.list_drafts().unwrap().len(), 1);
        assert_eq!(
            state.try_draft("legacy", Some("thread")).unwrap(),
            "old text"
        );

        state
            .remember_draft_destination("legacy", Some("thread"))
            .unwrap();
        assert_eq!(fs::read(&legacy).unwrap(), b"old text");
        fs::write(&legacy, "edited by the earlier client").unwrap();
        let mut state = LocalState::open_at(base.path(), SERVER, USER).unwrap();
        let listed = state.list_drafts().unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[1].address.room_id, "legacy");
        assert_eq!(listed[1].address.root_id.as_deref(), Some("thread"));
        assert_eq!(
            state.try_draft("legacy", Some("thread")).unwrap(),
            "edited by the earlier client"
        );
        let token = state.prepare_draft_discard("files", None).unwrap().unwrap();
        assert!(state.discard_draft(&token).unwrap());
        assert_eq!(state.list_drafts().unwrap().len(), 1);
    }

    #[test]
    fn ignores_copied_mismatched_and_damaged_address_or_destination_records() {
        let base = tempfile::tempdir().unwrap();
        let mut state = LocalState::open_at(base.path(), SERVER, USER).unwrap();
        let peer = LocalState::open_at(base.path(), SERVER, "peer").unwrap();
        for room in [
            "healthy",
            "wrongaddress",
            "corrupt",
            "oversized",
            "foreign",
            "badbody",
        ] {
            state.set_draft(room, None, "text").unwrap();
        }
        let indexed = |state: &LocalState, room| address_path(&state.path(room, None).unwrap());
        fs::copy(indexed(&state, "healthy"), indexed(&state, "wrongaddress")).unwrap();
        fs::write(indexed(&state, "corrupt"), b"{").unwrap();
        fs::write(indexed(&state, "oversized"), vec![b'a'; 1025]).unwrap();
        fs::copy(indexed(&state, "foreign"), indexed(&peer, "foreign")).unwrap();
        fs::write(peer.path("foreign", None).unwrap(), "peer legacy draft").unwrap();
        fs::write(state.path("badbody", None).unwrap(), [0xff]).unwrap();
        assert!(peer.list_drafts().unwrap().is_empty());
        let listed = state.list_drafts().unwrap();
        assert_eq!(
            listed
                .iter()
                .map(|entry| entry.address.room_id.as_str())
                .collect::<Vec<_>>(),
            ["foreign", "healthy"]
        );
        state
            .remember_draft_destination("wrongaddress", None)
            .unwrap();
        assert_eq!(state.list_drafts().unwrap().len(), 3);
        assert!(matches!(
            state.remember_draft_destination("../other", None),
            Err(Error::InvalidScope)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn skips_symlinked_metadata_and_draft_files() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let base = tempfile::tempdir().unwrap();
        let mut state = LocalState::open_at(base.path(), SERVER, USER).unwrap();
        state.set_draft("room", None, "text").unwrap();
        let path = state.path("room", None).unwrap();
        let indexed = address_path(&path);
        assert_eq!(
            fs::metadata(&indexed).unwrap().permissions().mode() & 0o077,
            0
        );
        let outside_address = base.path().join("outside-address");
        fs::rename(&indexed, &outside_address).unwrap();
        symlink(&outside_address, &indexed).unwrap();
        assert!(state.list_drafts().unwrap().is_empty());
        state.remember_draft_destination("room", None).unwrap();
        assert_eq!(state.list_drafts().unwrap().len(), 1);
        let token = state.prepare_draft_discard("room", None).unwrap().unwrap();
        let outside_draft = base.path().join("outside-draft");
        fs::rename(&path, &outside_draft).unwrap();
        symlink(&outside_draft, &path).unwrap();
        assert!(state.list_drafts().unwrap().is_empty());
        assert!(matches!(
            state.discard_draft(&token),
            Err(Error::InvalidLocalRecord)
        ));
        assert_eq!(fs::read(outside_draft).unwrap(), b"text");
    }

    #[test]
    fn discard_fences_edits_attachment_changes_and_pending_sends() {
        let base = tempfile::tempdir().unwrap();
        let open = || LocalState::open_at(base.path(), SERVER, USER).unwrap();
        let mut state = open();
        let mut peer = open();
        let address = ("room", Some("thread"));
        let (room, root) = address;
        state.set_draft(room, root, "original").unwrap();
        state
            .set_draft_file_ids(room, root, &[], &["file1".into()])
            .unwrap();
        let token = || open().prepare_draft_discard(room, root).unwrap().unwrap();
        let before_edit = token();
        peer.set_draft(room, root, "changed").unwrap();
        assert!(!state.discard_draft(&before_edit).unwrap());
        peer.set_draft(room, root, "original").unwrap();
        assert!(!state.discard_draft(&before_edit).unwrap());

        let before_files = token();
        peer.set_draft_file_ids(room, root, &["file1".into()], &["file2".into()])
            .unwrap();
        assert!(!state.discard_draft(&before_files).unwrap());
        let before_attempt = token();
        peer.record_draft_send(&PendingSend {
            pending_id: "attempt".into(),
            channel_id: room.into(),
            root_id: root.map(str::to_owned),
            body: "original".into(),
            file_ids: vec!["file2".into()],
        })
        .unwrap();
        assert!(state.list_drafts().unwrap()[0].has_pending_send);
        assert!(matches!(
            state.discard_draft(&before_attempt),
            Err(Error::PendingSendExists)
        ));
        assert!(matches!(
            state.prepare_draft_discard(room, root),
            Err(Error::PendingSendExists)
        ));
        assert_eq!(state.try_draft(room, root).unwrap(), "original");
        assert_eq!(state.draft_file_ids(room, root).unwrap(), ["file2"]);
        assert_eq!(
            state.pending_send(room, root).unwrap().unwrap().pending_id,
            "attempt"
        );
        assert!(peer.discard_send(room, root, "attempt").unwrap());
        assert!(!state.discard_draft(&before_attempt).unwrap());
        let confirmed = token();
        assert!(state.discard_draft(&confirmed).unwrap());
        assert!(!state.discard_draft(&confirmed).unwrap());
        assert!(state.list_drafts().unwrap().is_empty());
        assert!(state.try_draft(room, root).unwrap().is_empty());
        assert!(state.draft_file_ids(room, root).unwrap().is_empty());
    }

    #[test]
    fn discarding_is_scoped_to_the_original_account_and_generation() {
        let base = tempfile::tempdir().unwrap();
        let open = |user| LocalState::open_at(base.path(), SERVER, user).unwrap();
        let mut state = open(USER);
        let mut other = open("other");
        state.set_draft("room", None, "same text").unwrap();
        other.set_draft("room", None, "same text").unwrap();
        let token = state.prepare_draft_discard("room", None).unwrap().unwrap();
        assert!(!other.discard_draft(&token).unwrap());
        assert_eq!(other.try_draft("room", None).unwrap(), "same text");
        let indexed = address_path(&state.path("room", None).unwrap());
        let old_address = fs::read(&indexed).unwrap();
        state.erase_account().unwrap();
        assert!(!indexed.exists());
        assert!(matches!(
            state.discard_draft(&token),
            Err(Error::AccountErased)
        ));
        let mut new_generation = open(USER);
        new_generation.set_draft("room", None, "same text").unwrap();
        fs::write(indexed, old_address).unwrap();
        assert!(new_generation.list_drafts().unwrap().is_empty());
        assert!(!new_generation.discard_draft(&token).unwrap());
        assert_eq!(new_generation.try_draft("room", None).unwrap(), "same text");
    }
}
