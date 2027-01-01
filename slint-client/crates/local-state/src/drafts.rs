use crate::{
    Error, Result, SessionHandle,
    outbox::{PendingSend, RecordedSend},
};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, DirBuilder, File, TryLockError},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};
use tempfile::{Builder as TempBuilder, NamedTempFile};

pub(crate) enum SessionFenceFailure {
    KeepFenced,
    RestorePrevious,
}

pub struct LocalState {
    pub(crate) directory: PathBuf,
    drafts_root: PathBuf,
    account: String,
    pub(crate) generation: String,
    catalog_owned: bool,
    remembered_session: Option<SessionHandle>,
}

impl LocalState {
    /// Open the drafts for one account on one Mattermost installation.
    pub fn open(server: &str, user_id: &str) -> Result<Self> {
        let dirs = ProjectDirs::from("io.github", "ivaseeq", "Postroom")
            .ok_or(Error::DataDirectoryUnavailable)?;
        Self::open_at(dirs.data_local_dir(), server, user_id)
    }

    /// Open the active storage generation without creating or reviving an account.
    pub fn open_existing(server: &str, user_id: &str) -> Result<Self> {
        let dirs = ProjectDirs::from("io.github", "ivaseeq", "Postroom")
            .ok_or(Error::DataDirectoryUnavailable)?;
        Self::open_existing_at(dirs.data_local_dir(), server, user_id)
    }

    fn open_existing_at(base: &Path, server: &str, user_id: &str) -> Result<Self> {
        if server.trim().is_empty() || user_id.trim().is_empty() {
            return Err(Error::InvalidScope);
        }
        let drafts_root = base.join("drafts-v1");
        if !drafts_root.is_dir() {
            return Err(Error::AccountErased);
        }
        let _lock = lock_storage(&drafts_root)?;
        let account = storage_key("account", [server, user_id]);
        let directory = drafts_root.join(&account);
        let generation = fs::read_to_string(directory.join(GENERATION_FILE))?;
        if generation.is_empty() {
            return Err(Error::InvalidLocalRecord);
        }
        Ok(Self {
            directory,
            drafts_root,
            account,
            generation,
            catalog_owned: false,
            remembered_session: None,
        })
    }

    pub fn send_on_return(&self) -> Result<bool> {
        let _lock = self.lock_active()?;
        let file = match File::open(self.directory.join(COMPOSER_ENTER_FILE)) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err.into()),
        };
        let mut value = Vec::new();
        file.take(2).read_to_end(&mut value)?;
        match value.as_slice() {
            b"0" => Ok(false),
            b"1" => Ok(true),
            _ => Err(Error::InvalidLocalRecord),
        }
    }

    pub fn set_send_on_return(&self, enabled: bool) -> Result<()> {
        let _lock = self.lock_active()?;
        let mut pending = NamedTempFile::new_in(&self.directory)?;
        pending.write_all(if enabled { b"1" } else { b"0" })?;
        persist_file(pending, &self.directory.join(COMPOSER_ENTER_FILE))?;
        sync_directory(&self.directory)
    }

    /// Open an account under an explicitly isolated data directory.
    pub fn open_at(base: &Path, server: &str, user_id: &str) -> Result<Self> {
        if server.trim().is_empty() || user_id.trim().is_empty() {
            return Err(Error::InvalidScope);
        }
        let drafts_root = base.join("drafts-v1");
        create_private_dir(&drafts_root)?;
        let _lock = lock_storage(&drafts_root)?;
        let account = storage_key("account", [server, user_id]);
        remove_directory(&erased_path(&drafts_root, &account))?;
        let directory = drafts_root.join(&account);
        create_private_dir(&directory)?;
        let generation = open_generation(&directory)?;
        sync_directory(&drafts_root)?;
        Ok(Self {
            directory,
            drafts_root,
            account,
            generation,
            catalog_owned: false,
            remembered_session: None,
        })
    }

    pub(crate) fn open_for_session(base: &Path, server: &str, user_id: &str) -> Result<Self> {
        let mut state = Self::open_at(base, server, user_id)?;
        state.catalog_owned = true;
        Ok(state)
    }

    pub(crate) fn open_for_remembered_session(
        base: &Path,
        handle: &SessionHandle,
        server: &str,
        user_id: &str,
    ) -> Result<Self> {
        let mut state = Self::open_for_session(base, server, user_id)?;
        state.remembered_session = Some(handle.clone());
        Ok(state)
    }

    pub(crate) fn is_remembered_session_at(
        &self,
        base: &Path,
        handle: &SessionHandle,
    ) -> Result<bool> {
        Ok(self.remembered_session.as_ref() == Some(handle)
            && self.drafts_root.canonicalize()? == base.join("drafts-v1").canonicalize()?)
    }

    // Called under the catalog lock before publishing a replacement. A new
    // owner invalidates old writers without changing their draft/outbox files.
    pub(crate) fn bind_existing_session(
        base: &Path,
        server: &str,
        user_id: &str,
        owner: &str,
    ) -> Result<()> {
        let root = base.join("drafts-v1");
        if !root.try_exists()? {
            return Ok(());
        }
        let _lock = lock_storage(&root)?;
        let directory = root.join(storage_key("account", [server, user_id]));
        match fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.is_dir() => bind_generation(&directory, owner),
            Ok(_) => Err(Error::InvalidLocalRecord),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        }
    }

    // Hold the catalog and draft locks through publication. Only an exact
    // selected-account reauthentication may restore the previous writer on
    // failure before rename. Sync after rename cannot roll back the fence.
    pub(crate) fn publish_with_session_fence(
        base: &Path,
        server: &str,
        user_id: &str,
        owner: &str,
        on_failure: SessionFenceFailure,
        publish: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let root = base.join("drafts-v1");
        if !root.try_exists()? {
            return publish();
        }
        let _lock = lock_storage(&root)?;
        let directory = root.join(storage_key("account", [server, user_id]));
        match fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Err(Error::InvalidLocalRecord),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return publish(),
            Err(err) => return Err(err.into()),
        }
        if matches!(on_failure, SessionFenceFailure::KeepFenced) {
            bind_generation(&directory, owner)?;
            return publish();
        }
        let marker = directory.join(GENERATION_FILE);
        let previous = match fs::read_to_string(&marker) {
            Ok(generation) if generation == owner => {
                sync_directory(&directory)?;
                return publish();
            }
            Ok(generation) if valid_generation(&generation) => {
                // Prepare the rollback before changing the marker. In
                // particular, it needs no new file allocation after ENOSPC.
                let mut rollback = NamedTempFile::new_in(&directory)?;
                rollback.write_all(generation.as_bytes())?;
                rollback.as_file().sync_all()?;
                Some(rollback)
            }
            Ok(_) => return Err(Error::InvalidLocalRecord),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(err.into()),
        };
        let mut next = NamedTempFile::new_in(&directory)?;
        next.write_all(owner.as_bytes())?;
        persist_file(next, &marker)?;
        let result = sync_directory(&directory).and_then(|()| publish());
        if result.is_err() {
            if let Some(rollback) = previous {
                rollback.persist(&marker).map_err(|error| error.error)?;
            } else {
                match fs::remove_file(&marker) {
                    Ok(()) => {}
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err.into()),
                }
            }
            sync_directory(&directory)?;
        }
        result
    }

    /// Compatibility convenience accessor. Use [Self::try_draft] to surface a
    /// read failure separately from an empty draft.
    pub fn draft(&self, room: &str, root: Option<&str>) -> String {
        self.try_draft(room, root).unwrap_or_default()
    }

    pub fn try_draft(&self, room: &str, root: Option<&str>) -> Result<String> {
        let path = self.path(room, root)?;
        let _lock = self.lock_active()?;
        Ok(self.read_destination(&path)?.draft)
    }

    /// Read the editor and its current outbox reservation under the same lock.
    pub fn draft_with_pending_send(
        &self,
        room: &str,
        root: Option<&str>,
    ) -> Result<(String, Vec<String>, Option<PendingSend>)> {
        let path = self.path(room, root)?;
        let _lock = self.lock_active()?;
        let state = self.read_destination(&path)?;
        let files = self.read_draft_file_ids(&path)?;
        Ok((
            state.draft,
            files,
            state.pending.map(|attempt| attempt.send),
        ))
    }

    pub fn draft_file_ids(&self, room: &str, root: Option<&str>) -> Result<Vec<String>> {
        let path = self.path(room, root)?;
        let _lock = self.lock_active()?;
        self.read_draft_file_ids(&path)
    }

    /// Compare with the editor's previous IDs under the account lock. Other
    /// processes sharing this profile may have changed the same draft.
    pub fn set_draft_file_ids(
        &mut self,
        room: &str,
        root: Option<&str>,
        previous: &[String],
        ids: &[String],
    ) -> Result<()> {
        let path = self.path(room, root)?;
        let _lock = self.lock_active()?;
        if self.read_draft_file_ids(&path)? != previous || !valid_draft_file_ids(ids) {
            return Err(Error::InvalidLocalRecord);
        }
        let mut state = self.read_destination(&path)?;
        if let Some(attempt) = &mut state.pending {
            // Persist the conservative acknowledgement rule before the edit.
            attempt.preserve_draft = true;
            self.write_destination(&path, &state)?;
        }
        self.write_draft_file_ids(&path, ids)?;
        if !ids.is_empty() || !state.draft.trim().is_empty() {
            self.index_draft_after_write(room, root, &path);
        }
        Ok(())
    }

    pub(crate) fn read_draft_file_ids(&self, draft: &Path) -> Result<Vec<String>> {
        let path = attachment_path(draft)?;
        let file = match File::open(path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err.into()),
        };
        // Five alphanumeric IDs fit comfortably within this limit as JSON.
        const MAX_RECORD_BYTES: u64 = 512;
        let mut record = Vec::new();
        file.take(MAX_RECORD_BYTES + 1).read_to_end(&mut record)?;
        if record.len() as u64 > MAX_RECORD_BYTES {
            return Err(Error::InvalidLocalRecord);
        }
        let ids: Vec<String> =
            serde_json::from_slice(&record).map_err(|_| Error::InvalidLocalRecord)?;
        if !valid_draft_file_ids(&ids) {
            return Err(Error::InvalidLocalRecord);
        }
        Ok(ids)
    }

    pub(crate) fn write_draft_file_ids(&self, draft: &Path, ids: &[String]) -> Result<()> {
        let path = attachment_path(draft)?;
        if ids.is_empty() {
            return match fs::remove_file(path) {
                Ok(()) => sync_directory(&self.directory),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(err.into()),
            };
        }
        let mut pending = NamedTempFile::new_in(&self.directory)?;
        let record = serde_json::to_vec(ids).map_err(|_| Error::InvalidLocalRecord)?;
        pending.write_all(&record)?;
        persist_file(pending, &path)?;
        sync_directory(&self.directory)
    }

    /// Replace only the editable draft. An attempted send keeps its original
    /// copy of the text and file IDs, even if the editor changes again.
    pub fn set_draft(&mut self, room: &str, root: Option<&str>, text: &str) -> Result<()> {
        self.update_draft(room, root, None, text, Self::lock_active, || true)
            .map(|_| ())
    }

    /// Attempt an editor write without waiting for the storage lock. A busy
    /// lock is an I/O error with kind WouldBlock. A denied publication returns
    /// false. Once permitted, the rename or unlink may complete after a cancel.
    pub fn try_set_draft(
        &mut self,
        room: &str,
        root: Option<&str>,
        text: &str,
        permit_publication: impl FnOnce() -> bool,
    ) -> Result<bool> {
        self.try_set_draft_with_lock_status(room, root, text, permit_publication)
            .map_err(legacy_lock_error)
    }

    /// Like `try_set_draft`, with a distinct error for contention at lock acquisition.
    pub fn try_set_draft_with_lock_status(
        &mut self,
        room: &str,
        root: Option<&str>,
        text: &str,
        permit_publication: impl FnOnce() -> bool,
    ) -> Result<bool> {
        self.update_draft(
            room,
            root,
            None,
            text,
            Self::try_lock_active,
            permit_publication,
        )
    }

    /// Recover edits made without a working writer. Compare under the same
    /// account lock as the write so a previously unseen draft stays intact.
    pub fn recover_draft(
        &mut self,
        room: &str,
        root: Option<&str>,
        original: &str,
        text: &str,
    ) -> Result<bool> {
        self.update_draft(room, root, Some(original), text, Self::lock_active, || true)
    }

    /// Recover against the original draft without waiting for another lock holder.
    pub fn try_recover_draft(
        &mut self,
        room: &str,
        root: Option<&str>,
        original: &str,
        text: &str,
    ) -> Result<bool> {
        self.update_draft(
            room,
            root,
            Some(original),
            text,
            Self::try_lock_active,
            || true,
        )
        .map_err(legacy_lock_error)
    }

    fn update_draft(
        &mut self,
        room: &str,
        root: Option<&str>,
        expected: Option<&str>,
        text: &str,
        lock: impl FnOnce(&Self) -> Result<File>,
        permit_publication: impl FnOnce() -> bool,
    ) -> Result<bool> {
        let path = self.path(room, root)?;
        let _lock = lock(self)?;
        let mut state = self.read_destination(&path)?;
        if state.draft == text {
            // Another handle may see a rename or unlink before its directory
            // sync succeeds. Confirm the directory before acknowledging a retry.
            if !permit_publication() {
                return Ok(false);
            }
            sync_directory(&self.directory)?;
        } else {
            if expected.is_some_and(|value| state.draft != value) {
                return Ok(false);
            }
            if let Some(attempt) = &mut state.pending {
                attempt.preserve_draft = true;
            }
            state.draft = text.to_owned();
            if !self.write_destination_if(&path, &state, permit_publication)? {
                return Ok(false);
            }
        }
        if !text.trim().is_empty() {
            self.index_draft_after_write(room, root, &path);
        }
        Ok(true)
    }

    /// Erase the selected account's drafts and unconfirmed sends on explicit
    /// sign-out. A reopened scope gets a fresh generation, so late tasks using
    /// an old handle cannot recreate or erase its data. For a handle opened
    /// through the session catalog, use the catalog's sign_out operation.
    pub fn erase_account(&mut self) -> Result<()> {
        if self.catalog_owned {
            return Err(Error::SessionSignOutRequired);
        }
        let _lock = lock_storage(&self.drafts_root)?;
        let erased = erased_path(&self.drafts_root, &self.account);
        match fs::read_to_string(self.directory.join(GENERATION_FILE)) {
            Ok(generation) if generation == self.generation => {
                fs::rename(&self.directory, &erased)?;
                sync_directory(&self.drafts_root)?;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                // The directory may already be retired after an interrupted
                // cleanup. Refuse to touch a live directory without its marker.
                match fs::symlink_metadata(&self.directory) {
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err.into()),
                    Ok(_) => return Err(Error::AccountErased),
                }
            }
            Err(err) => return Err(err.into()),
            Ok(_) => return Err(Error::AccountErased),
        }
        remove_directory(&erased)?;
        sync_directory(&self.drafts_root)
    }

    pub(crate) fn capture_erasure(base: &Path, server: &str, user_id: &str) -> DraftErasure {
        let account = storage_key("account", [server, user_id]);
        let root = base.join("drafts-v1");
        let generation = lock_storage(&root).ok().and_then(|_lock| {
            fs::read_to_string(root.join(&account).join(GENERATION_FILE))
                .ok()
                .filter(|value| valid_generation(value))
        });
        DraftErasure {
            account,
            generation,
        }
    }

    pub(crate) fn path(&self, room: &str, root: Option<&str>) -> Result<PathBuf> {
        if room.trim().is_empty() {
            return Err(Error::InvalidScope);
        }
        Ok(self
            .directory
            .join(storage_key("draft", [room].into_iter().chain(root))))
    }

    pub(crate) fn matches_account(&self, server: &str, user_id: &str) -> bool {
        self.account == storage_key("account", [server, user_id])
    }

    pub(crate) fn lock_active(&self) -> Result<File> {
        self.check_generation(lock_storage(&self.drafts_root)?)
    }

    fn try_lock_active(&self) -> Result<File> {
        let lock = open_storage_lock(&self.drafts_root)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(Error::DraftLockBusy),
            Err(TryLockError::Error(error)) => return Err(error.into()),
        }
        self.check_generation(lock)
    }

    fn check_generation(&self, lock: File) -> Result<File> {
        match fs::read_to_string(self.directory.join(GENERATION_FILE)) {
            Ok(generation) if generation == self.generation => Ok(lock),
            Ok(_) => Err(Error::AccountErased),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Err(Error::AccountErased),
            Err(err) => Err(err.into()),
        }
    }

    pub(crate) fn read_destination(&self, path: &Path) -> Result<DestinationState> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(DestinationState::default());
            }
            Err(err) => return Err(err.into()),
        };
        if let Some(record) = bytes.strip_prefix(OUTBOX_HEADER) {
            let state: DestinationState =
                serde_json::from_slice(record).map_err(|_| Error::InvalidLocalRecord)?;
            let attempt = state.pending.as_ref().ok_or(Error::InvalidLocalRecord)?;
            if !attempt.send.valid()
                || self.path(&attempt.send.channel_id, attempt.send.root_id.as_deref())? != path
            {
                return Err(Error::InvalidLocalRecord);
            }
            Ok(state)
        } else {
            // Pre-outbox files contain the editor text as UTF-8.
            Ok(DestinationState {
                draft: String::from_utf8(bytes).map_err(|_| Error::InvalidLocalRecord)?,
                pending: None,
            })
        }
    }

    pub(crate) fn write_destination(&self, path: &Path, state: &DestinationState) -> Result<()> {
        self.write_destination_if(path, state, || true).map(|_| ())
    }

    fn write_destination_if(
        &self,
        path: &Path,
        state: &DestinationState,
        permit_publication: impl FnOnce() -> bool,
    ) -> Result<bool> {
        if state.pending.is_none() && state.draft.is_empty() {
            if !permit_publication() {
                return Ok(false);
            }
            return match fs::remove_file(path) {
                Ok(()) => sync_directory(&self.directory).map(|_| true),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(true),
                Err(err) => Err(err.into()),
            };
        }

        let mut pending = NamedTempFile::new_in(&self.directory)?;
        if state.pending.is_some() {
            pending.write_all(OUTBOX_HEADER)?;
            // Serialize before writing so I/O errors remain distinct from format errors.
            let record = serde_json::to_vec(state).map_err(|_| Error::InvalidLocalRecord)?;
            pending.write_all(&record)?;
        } else {
            pending.write_all(state.draft.as_bytes())?;
        }
        pending.as_file().sync_all()?;
        if !permit_publication() {
            return Ok(false);
        }
        pending.persist(path).map_err(|error| error.error)?;
        sync_directory(&self.directory)?;
        Ok(true)
    }
}

#[derive(Deserialize, Serialize)]
pub(crate) struct DraftErasure {
    account: String,
    generation: Option<String>,
}

fn valid_generation(value: &str) -> bool {
    !value.is_empty() && !value.chars().any(char::is_control)
}

impl DraftErasure {
    pub(crate) fn valid(&self) -> bool {
        self.account.len() == 64
            && self.account.bytes().all(|byte| byte.is_ascii_hexdigit())
            && self.generation.as_deref().is_none_or(valid_generation)
    }

    pub(crate) fn complete(&self, base: &Path) -> Result<()> {
        let drafts_root = base.join("drafts-v1");
        if !drafts_root.try_exists()? {
            return Ok(());
        }
        // The catalog journals ownership before unlinking. Every later
        // catalog open/remember for this account must finish this journal
        // under the same lock, including when the marker was unreadable.
        let _lock = lock_storage(&drafts_root)?;
        let directory = drafts_root.join(&self.account);
        let erased = erased_path(&drafts_root, &self.account);
        match fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.is_dir() => {
                if let Some(expected) = &self.generation
                    && let Ok(current) = fs::read_to_string(directory.join(GENERATION_FILE))
                    && valid_generation(&current)
                    && &current != expected
                {
                    return Ok(());
                }
                fs::rename(&directory, &erased)?;
            }
            Ok(_) => return Err(Error::InvalidLocalRecord),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        sync_directory(&drafts_root)?;
        remove_directory(&erased)?;
        sync_directory(&drafts_root)
    }
}

fn legacy_lock_error(error: Error) -> Error {
    match error {
        Error::DraftLockBusy => io::Error::from(TryLockError::WouldBlock).into(),
        other => other,
    }
}

// This lock stays outside account directories so the same lock coordinates
// any active reader, read-modify-write operation, and explicit erasure.
pub(crate) fn lock_storage(root: &Path) -> Result<File> {
    let lock = open_storage_lock(root)?;
    lock.lock()?;
    Ok(lock)
}

fn open_storage_lock(root: &Path) -> Result<File> {
    let mut options = File::options();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    Ok(options.open(root.join(".updates.lock"))?)
}

const GENERATION_FILE: &str = ".generation";
const COMPOSER_ENTER_FILE: &str = ".composer-enter-v1";

fn bind_generation(directory: &Path, owner: &str) -> Result<()> {
    let marker = directory.join(GENERATION_FILE);
    match fs::read_to_string(&marker) {
        Ok(existing) if existing == owner => return sync_directory(directory),
        Ok(existing) if valid_generation(&existing) => {}
        Ok(_) => return Err(Error::InvalidLocalRecord),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    let mut pending = NamedTempFile::new_in(directory)?;
    pending.write_all(owner.as_bytes())?;
    persist_file(pending, &marker)?;
    sync_directory(directory)
}

fn open_generation(directory: &Path) -> Result<String> {
    let marker = directory.join(GENERATION_FILE);
    match fs::read_to_string(&marker) {
        Ok(generation) if !generation.is_empty() => return Ok(generation),
        Ok(_) => return Err(Error::InvalidLocalRecord),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    let mut pending = TempBuilder::new()
        .prefix(".generation-")
        .rand_bytes(24)
        .tempfile_in(directory)?;
    let generation = pending
        .path()
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or(Error::InvalidLocalRecord)?
        .to_owned();
    pending.write_all(generation.as_bytes())?;
    persist_file(pending, &marker)?;
    sync_directory(directory)?;
    Ok(generation)
}

pub(crate) fn persist_file(pending: NamedTempFile, path: &Path) -> Result<()> {
    pending.as_file().sync_all()?;
    pending.persist(path).map_err(|err| err.error)?;
    Ok(())
}

fn erased_path(root: &Path, account: &str) -> PathBuf {
    root.join(format!(".erased-{account}"))
}

fn remove_directory(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

#[cfg(all(test, unix))]
thread_local! {
    pub(crate) static FAIL_NEXT_DIRECTORY_SYNC: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

pub(crate) fn sync_directory(_directory: &Path) -> Result<()> {
    #[cfg(all(test, unix))]
    if FAIL_NEXT_DIRECTORY_SYNC.with(|failure| {
        let mut failure = failure.borrow_mut();
        failure.as_deref() == Some(_directory) && failure.take().is_some()
    }) {
        return Err(io::Error::other("fixture draft directory sync failed after rename").into());
    }
    #[cfg(unix)]
    File::open(_directory)?.sync_all()?;
    Ok(())
}

// The invalid UTF-8 leading byte cannot collide with previous plain-text drafts.
const OUTBOX_HEADER: &[u8] = b"\xffPostroom-outbox-v1\n";

// A separate private record preserves text and outbox readability on rollback.
pub(crate) fn attachment_path(draft: &Path) -> Result<PathBuf> {
    let key = draft
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or(Error::InvalidLocalRecord)?;
    Ok(draft.with_file_name(format!(".attachments-v1-{key}")))
}

pub(crate) fn valid_draft_file_ids(ids: &[String]) -> bool {
    ids.len() <= 5
        && ids.iter().enumerate().all(|(index, id)| {
            !id.is_empty()
                && id.len() <= 64
                && id.bytes().all(|byte| byte.is_ascii_alphanumeric())
                && !ids[..index].contains(id)
        })
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct DestinationState {
    pub(crate) draft: String,
    pub(crate) pending: Option<RecordedSend>,
}

pub(crate) fn storage_key<'a>(
    domain: &str,
    components: impl IntoIterator<Item = &'a str>,
) -> String {
    let mut hash = Sha256::new();
    hash.update(domain.as_bytes());
    hash.update([0]);
    for component in components {
        hash.update((component.len() as u64).to_be_bytes());
        hash.update(component.as_bytes());
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    hash.finalize()
        .into_iter()
        .flat_map(|byte| [HEX[(byte >> 4) as usize], HEX[(byte & 0x0f) as usize]])
        .map(char::from)
        .collect()
}

pub(crate) fn create_private_dir(path: &Path) -> Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Invalid draft directory").into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Draft directory must be private",
            )
            .into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use tempfile::tempdir;

    #[test]
    fn return_mode_is_scoped_to_account_and_erased_with_its_generation() {
        let base = tempdir().unwrap();
        let server = "https://workspace.example/a";
        let mut first = LocalState::open_at(base.path(), server, "alice").unwrap();
        let editor = LocalState::open_existing_at(base.path(), server, "alice").unwrap();
        assert!(!editor.send_on_return().unwrap());
        editor.set_send_on_return(true).unwrap();
        first.set_draft("channel", None, "unsent").unwrap();
        assert!(
            LocalState::open_existing_at(base.path(), server, "alice")
                .unwrap()
                .send_on_return()
                .unwrap()
        );
        assert_eq!(first.draft("channel", None), "unsent");
        assert!(first.pending_sends().unwrap().is_empty());
        editor.set_send_on_return(false).unwrap();
        assert!(!first.send_on_return().unwrap());
        editor.set_send_on_return(true).unwrap();

        for (other_server, user) in [(server, "bob"), ("https://workspace.example/b", "alice")] {
            assert!(LocalState::open_existing_at(base.path(), other_server, user).is_err());
            let other = LocalState::open_at(base.path(), other_server, user).unwrap();
            assert!(!other.send_on_return().unwrap());
        }

        first.erase_account().unwrap();
        assert!(LocalState::open_existing_at(base.path(), server, "alice").is_err());
        assert!(editor.set_send_on_return(false).is_err());
        let fresh = LocalState::open_at(base.path(), server, "alice").unwrap();
        assert!(editor.set_send_on_return(true).is_err());
        assert!(!fresh.send_on_return().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn retry_requires_directory_sync_after_draft_publication() {
        let base = tempdir().unwrap();
        let mut store =
            LocalState::open_at(base.path(), "https://example.invalid", "viewer").unwrap();
        let directory = store.directory.clone();
        let fail_next_sync = || {
            FAIL_NEXT_DIRECTORY_SYNC.with(|failure| {
                assert!(failure.replace(Some(directory.clone())).is_none());
            });
        };

        for (room, text) in [("replace", "exact new draft"), ("remove", "")] {
            store.set_draft(room, None, "previous draft").unwrap();
            let path = store.path(room, None).unwrap();
            for _ in 0..2 {
                fail_next_sync();
                assert!(matches!(
                    store.try_set_draft_with_lock_status(room, None, text, || true),
                    Err(Error::DraftIo(error)) if error.to_string()
                        == "fixture draft directory sync failed after rename"
                ));
                assert_eq!(store.try_draft(room, None).unwrap(), text);
                assert_eq!(path.exists(), !text.is_empty());
            }
            assert!(
                store
                    .try_set_draft_with_lock_status(room, None, text, || true)
                    .unwrap()
            );
            assert_eq!(store.try_draft(room, None).unwrap(), text);
        }
    }

    #[cfg(unix)]
    #[test]
    fn independently_opened_draft_retry_requires_directory_sync() {
        let server = "https://example.invalid";
        for open_before_failure in [true, false] {
            for text in ["exact replacement", ""] {
                let base = tempdir().unwrap();
                let mut writer = LocalState::open_at(base.path(), server, "viewer").unwrap();
                writer.set_draft("room", None, "previous draft").unwrap();
                let open = || LocalState::open_existing_at(base.path(), server, "viewer").unwrap();
                let peer = open_before_failure.then(open);
                let fail_next_sync = || {
                    FAIL_NEXT_DIRECTORY_SYNC.with(|failure| {
                        assert!(failure.replace(Some(writer.directory.clone())).is_none());
                    });
                };

                fail_next_sync();
                assert!(matches!(
                    writer.try_set_draft_with_lock_status("room", None, text, || true),
                    Err(Error::DraftIo(_))
                ));
                let mut peer = peer.unwrap_or_else(open);
                assert_eq!(writer.generation, peer.generation);
                assert_eq!(peer.try_draft("room", None).unwrap(), text);

                FAIL_NEXT_DIRECTORY_SYNC.with(|failure| {
                    assert!(failure.replace(Some(peer.directory.clone())).is_none());
                });
                assert!(matches!(
                    peer.try_set_draft_with_lock_status("room", None, text, || true),
                    Err(Error::DraftIo(_))
                ));
                assert!(
                    peer.try_set_draft_with_lock_status("room", None, text, || true)
                        .unwrap()
                );
                assert_eq!(open().try_draft("room", None).unwrap(), text);
            }
        }
    }

    #[test]
    fn cancelled_draft_publication_preserves_the_previous_record() {
        let base = tempdir().unwrap();
        let mut editor =
            LocalState::open_at(base.path(), "https://example.invalid", "viewer").unwrap();
        editor.set_draft("room", None, "saved").unwrap();
        let path = editor.path("room", None).unwrap();
        for draft in ["replacement", ""] {
            let mut checked = false;
            assert!(
                !editor
                    .try_set_draft("room", None, draft, || {
                        assert_eq!(fs::read(&path).unwrap(), b"saved");
                        checked = true;
                        false
                    })
                    .unwrap()
            );
            assert!(checked);
            assert_eq!(fs::read(&path).unwrap(), b"saved");
        }
        assert!(
            editor
                .try_set_draft("room", None, "replacement", || true)
                .unwrap()
        );
        assert_eq!(editor.try_draft("room", None).unwrap(), "replacement");
    }

    #[test]
    fn try_recovery_respects_a_held_lock_and_compares_before_writing() {
        let base = tempdir().unwrap();
        let open =
            || LocalState::open_at(base.path(), "https://example.invalid", "viewer").unwrap();
        let mut editor = open();
        let mut peer = open();
        peer.set_draft("room", None, "original").unwrap();
        let lock = lock_storage(&peer.drafts_root).unwrap();
        assert!(matches!(
            editor.try_recover_draft("room", None, "original", "retained"),
            Err(Error::DraftIo(error)) if error.kind() == io::ErrorKind::WouldBlock
        ));
        drop(lock);
        assert_eq!(peer.try_draft("room", None).unwrap(), "original");
        peer.set_draft("room", None, "newer").unwrap();
        assert!(
            !editor
                .try_recover_draft("room", None, "original", "retained")
                .unwrap()
        );
        assert_eq!(peer.try_draft("room", None).unwrap(), "newer");
        assert!(
            editor
                .try_recover_draft("room", None, "newer", "retained")
                .unwrap()
        );
        assert_eq!(peer.try_draft("room", None).unwrap(), "retained");
        peer.erase_account().unwrap();
        let fresh = open();
        assert!(matches!(
            editor.try_recover_draft("room", None, "", "stale"),
            Err(Error::AccountErased)
        ));
        assert_eq!(fresh.try_draft("room", None).unwrap(), "");
    }

    #[test]
    fn recovery_does_not_replace_an_unseen_draft_or_cross_an_erasure() {
        let base = tempfile::tempdir().unwrap();
        let open = || LocalState::open_at(base.path(), "https://example.invalid", "user").unwrap();
        let mut session = open();
        let mut peer = open();
        peer.set_draft("room", None, "prior").unwrap();
        assert!(
            !session
                .recover_draft("room", None, "", "replacement")
                .unwrap()
        );
        assert_eq!(peer.draft("room", None), "prior");
        assert!(
            session
                .recover_draft("room", Some("reply"), "", "new")
                .unwrap()
        );
        assert!(
            session
                .recover_draft("room", None, "prior", "edited")
                .unwrap()
        );
        assert_eq!(peer.draft("room", Some("reply")), "new");
        assert_eq!(peer.draft("room", None), "edited");
        peer.erase_account().unwrap();
        let next = open();
        assert!(session.recover_draft("room", None, "", "stale").is_err());
        assert!(next.draft("room", None).is_empty());
    }

    #[test]
    fn drafts_survive_reopen_and_isolate_account_installation_room_and_root() {
        let base = tempdir().unwrap();
        let server = "https://workspace.example/a";
        let mut first = LocalState::open_at(base.path(), server, "me").unwrap();
        first.set_draft("channel", None, "  Hello 世界\n").unwrap();
        first
            .set_draft("channel", Some("post1"), "reply one")
            .unwrap();
        first
            .set_draft("channel", Some("post2"), "reply two")
            .unwrap();
        first
            .set_draft("another", Some("post1"), "other channel")
            .unwrap();
        drop(first);

        let mut opened = LocalState::open_at(base.path(), server, "me").unwrap();
        assert_eq!(opened.draft("channel", None), "  Hello 世界\n");
        assert_eq!(opened.draft("channel", Some("post1")), "reply one");
        assert_eq!(opened.draft("channel", Some("post2")), "reply two");
        assert_eq!(opened.draft("another", Some("post1")), "other channel");

        for (server, user) in [
            (server, "peer"),
            ("https://workspace.example/b", "me"),
            ("https://other.example/a", "me"),
        ] {
            let scoped = LocalState::open_at(base.path(), server, user).unwrap();
            assert!(scoped.draft("channel", None).is_empty());
            assert!(scoped.draft("channel", Some("post1")).is_empty());
        }

        opened.set_draft("channel", Some("post1"), "").unwrap();
        opened.set_draft("channel", Some("post1"), "").unwrap();
        assert!(
            opened
                .try_draft("channel", Some("post1"))
                .unwrap()
                .is_empty()
        );
        assert_eq!(opened.draft("channel", Some("post2")), "reply two");
        opened.set_draft("channel", None, " ").unwrap();
        assert_eq!(opened.draft("channel", None), " ");
    }

    #[test]
    fn unusual_ids_cannot_alias_or_escape_the_storage_directory() {
        let base = tempdir().unwrap();
        let mut state =
            LocalState::open_at(base.path(), "https://workspace.example", "../test").unwrap();
        let channel = "../../not-a-path";
        state.set_draft(channel, None, "channel").unwrap();
        state
            .set_draft(channel, Some(""), "empty but specified root")
            .unwrap();
        state.set_draft("a", Some("bc"), "split one").unwrap();
        state.set_draft("ab", Some("c"), "split two").unwrap();
        assert_eq!(state.draft(channel, None), "channel");
        assert_eq!(state.draft(channel, Some("")), "empty but specified root");
        assert_eq!(state.draft("a", Some("bc")), "split one");
        assert_eq!(state.draft("ab", Some("c")), "split two");
        assert_eq!(fs::read_dir(base.path()).unwrap().count(), 1);
    }

    #[test]
    fn separate_handles_replace_full_drafts_without_clobbering_other_conversations() {
        let base = tempdir().unwrap();
        let mut writer = LocalState::open_at(base.path(), "https://fixture.example", "me").unwrap();
        let mut peer = LocalState::open_at(base.path(), "https://fixture.example", "me").unwrap();
        let previous = "a".repeat(16_384);
        let next = "字".repeat(16_384);
        writer.set_draft("room", None, &previous).unwrap();

        thread::scope(|scope| {
            let (previous, next) = (&previous, &next);
            scope.spawn(move || {
                for _ in 0..12 {
                    writer.set_draft("room", None, next).unwrap();
                    writer.set_draft("room", None, previous).unwrap();
                }
                writer.set_draft("room", None, next).unwrap();
            });
            for _ in 0..12 {
                peer.set_draft("elsewhere", Some("thread"), "keep me")
                    .unwrap();
                let draft = peer.try_draft("room", None).unwrap();
                assert!(draft == *previous || draft == *next);
            }
        });
        assert_eq!(peer.draft("room", None), next);
        assert_eq!(peer.draft("elsewhere", Some("thread")), "keep me");
    }

    #[test]
    fn directory_failure_is_not_reported_as_a_successful_write() {
        let base = tempdir().unwrap();
        let mut state = LocalState::open_at(base.path(), "https://fixture.example", "me").unwrap();
        let path = state.path("room", None).unwrap();
        fs::create_dir(path).unwrap();
        assert!(state.try_draft("room", None).is_err());
        assert!(state.set_draft("room", None, "new text").is_err());
        assert!(state.set_draft("room", None, "").is_err());
    }

    #[test]
    #[cfg(unix)]
    fn private_files_and_directories() {
        use std::os::unix::fs::PermissionsExt;

        let base = tempdir().unwrap();
        let mut state = LocalState::open_at(base.path(), "https://fixture.example", "me").unwrap();
        state.set_draft("room", None, "one").unwrap();
        state.set_draft("room", None, "two").unwrap();
        let path = state.path("room", None).unwrap();
        for path in [
            path.as_path(),
            &state.directory,
            state.directory.parent().unwrap(),
        ] {
            assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o077, 0);
        }
    }
}

#[cfg(test)]
mod attachment_tests {
    use super::*;
    use crate::{ConfirmedSend, PendingSend};

    #[test]
    fn attachment_refs_survive_reopen_only_in_the_original_scope() {
        let temp = tempfile::tempdir().unwrap();
        let server = "https://fixture.example";
        let open = |server, user| LocalState::open_at(temp.path(), server, user).unwrap();
        let mut state = open(server, "author");
        state
            .set_draft("room", Some("root"), "existing draft")
            .unwrap();
        state
            .set_draft_file_ids("room", Some("root"), &[], &["fixturefile".into()])
            .unwrap();
        drop(state);

        let mut state = open(server, "author");
        assert_eq!(
            state.try_draft("room", Some("root")).unwrap(),
            "existing draft"
        );
        let refs = state.draft_file_ids("room", Some("root")).unwrap();
        assert_eq!(refs, ["fixturefile"]);
        for (room, root) in [
            ("room", None),
            ("other-room", Some("root")),
            ("room", Some("other-root")),
        ] {
            assert!(state.draft_file_ids(room, root).unwrap().is_empty());
        }
        for another in [
            open(server, "other-author"),
            open("https://other.example", "author"),
        ] {
            assert!(
                another
                    .draft_file_ids("room", Some("root"))
                    .unwrap()
                    .is_empty()
            );
        }

        let make_send = |file_ids| PendingSend {
            pending_id: "pending".into(),
            channel_id: "room".into(),
            root_id: Some("root".into()),
            body: "existing draft".into(),
            file_ids,
        };
        assert!(state.record_draft_send(&make_send(vec![])).is_err());
        state.record_draft_send(&make_send(refs.clone())).unwrap();
        // A newer attachment edit preserves the text and leaves the attempt intact.
        state
            .set_draft_file_ids("room", Some("root"), &refs, &["newfile".into()])
            .unwrap();
        let mut state = open(server, "author");
        assert_eq!(state.pending_sends().unwrap()[0].file_ids, refs);
        let complete = state
            .confirm_send(ConfirmedSend {
                server,
                user_id: "author",
                channel_id: "room",
                root_id: Some("root"),
                pending_id: "pending",
            })
            .unwrap()
            .unwrap();
        assert!(!complete.draft_cleared);
        let state = open(server, "author");
        assert_eq!(
            state.try_draft("room", Some("root")).unwrap(),
            "existing draft"
        );
        assert_eq!(
            state.draft_file_ids("room", Some("root")).unwrap(),
            ["newfile"]
        );
        assert!(state.pending_sends().unwrap().is_empty());
    }
}
