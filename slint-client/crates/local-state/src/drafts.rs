use crate::{Error, Result, outbox::RecordedSend};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, DirBuilder, File},
    io::{self, Write},
    path::{Path, PathBuf},
};
use tempfile::{Builder as TempBuilder, NamedTempFile};

pub struct LocalState {
    pub(crate) directory: PathBuf,
    drafts_root: PathBuf,
    account: String,
    generation: String,
}

impl LocalState {
    /// Open the drafts for one account on one Mattermost installation.
    pub fn open(server: &str, user_id: &str) -> Result<Self> {
        let dirs = ProjectDirs::from("io.github", "ivaseeq", "Postroom")
            .ok_or(Error::DataDirectoryUnavailable)?;
        Self::open_at(dirs.data_local_dir(), server, user_id)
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
        })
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

    /// Replace only the editable draft. An attempted send keeps its original
    /// copy of the text and file IDs, even if the editor changes again.
    pub fn set_draft(&mut self, room: &str, root: Option<&str>, text: &str) -> Result<()> {
        let path = self.path(room, root)?;
        let _lock = self.lock_active()?;
        let mut state = self.read_destination(&path)?;
        if state.draft == text {
            return Ok(());
        }
        if let Some(attempt) = &mut state.pending {
            attempt.preserve_draft = true;
        }
        state.draft = text.to_owned();
        self.write_destination(&path, &state)
    }

    /// Erase the selected account's drafts and unconfirmed sends on explicit
    /// sign-out. A reopened scope gets a fresh generation, so late tasks using
    /// an old handle cannot recreate or erase its data.
    pub fn erase_account(&mut self) -> Result<()> {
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
        let lock = lock_storage(&self.drafts_root)?;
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
        if state.pending.is_none() && state.draft.is_empty() {
            return match fs::remove_file(path) {
                Ok(()) => sync_directory(&self.directory),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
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
        persist_file(pending, path)?;
        sync_directory(&self.directory)
    }
}

// This lock stays outside account directories so the same lock coordinates
// any active reader, read-modify-write operation, and explicit erasure.
fn lock_storage(root: &Path) -> Result<File> {
    let mut options = File::options();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock = options.open(root.join(".updates.lock"))?;
    lock.lock()?;
    Ok(lock)
}

const GENERATION_FILE: &str = ".generation";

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

fn persist_file(pending: NamedTempFile, path: &Path) -> Result<()> {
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

fn sync_directory(_directory: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(_directory)?.sync_all()?;
    Ok(())
}

// The invalid UTF-8 leading byte cannot collide with previous plain-text drafts.
const OUTBOX_HEADER: &[u8] = b"\xffPostroom-outbox-v1\n";

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct DestinationState {
    pub(crate) draft: String,
    pub(crate) pending: Option<RecordedSend>,
}

fn storage_key<'a>(domain: &str, components: impl IntoIterator<Item = &'a str>) -> String {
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

fn create_private_dir(path: &Path) -> Result<()> {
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
