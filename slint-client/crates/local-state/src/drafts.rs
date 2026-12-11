use crate::{Error, Result};
use directories::ProjectDirs;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, DirBuilder},
    io::{self, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

pub struct LocalState {
    directory: PathBuf,
}

impl LocalState {
    /// Open the drafts for one account on one Mattermost installation.
    pub fn open(server: &str, user_id: &str) -> Result<Self> {
        let dirs = ProjectDirs::from("io.github", "ivaseeq", "Postroom")
            .ok_or(Error::DataDirectoryUnavailable)?;
        Self::open_at(dirs.data_local_dir(), server, user_id)
    }

    fn open_at(base: &Path, server: &str, user_id: &str) -> Result<Self> {
        if server.trim().is_empty() || user_id.trim().is_empty() {
            return Err(Error::InvalidScope);
        }
        let drafts = base.join("drafts-v1");
        create_private_dir(&drafts)?;
        let directory = drafts.join(storage_key("account", [server, user_id]));
        create_private_dir(&directory)?;
        Ok(Self { directory })
    }

    /// Compatibility convenience accessor. Use [Self::try_draft] to surface a
    /// read failure separately from an empty draft.
    pub fn draft(&self, room: &str, root: Option<&str>) -> String {
        self.try_draft(room, root).unwrap_or_default()
    }

    pub fn try_draft(&self, room: &str, root: Option<&str>) -> Result<String> {
        let path = self.path(room, root)?;
        match fs::read_to_string(path) {
            Ok(text) => Ok(text),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(String::new()),
            Err(err) => Err(err.into()),
        }
    }

    /// Replace only this draft. An empty string clears it, while whitespace is
    /// kept as entered. Each commit replaces the previous text atomically.
    pub fn set_draft(&mut self, room: &str, root: Option<&str>, text: &str) -> Result<()> {
        let path = self.path(room, root)?;
        if text.is_empty() {
            match fs::remove_file(path) {
                Ok(()) => return self.sync_directory(),
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(err) => return Err(err.into()),
            }
        }

        let mut pending = NamedTempFile::new_in(&self.directory)?;
        pending.write_all(text.as_bytes())?;
        pending.as_file().sync_all()?;
        pending.persist(path).map_err(|err| err.error)?;
        self.sync_directory()
    }

    fn path(&self, room: &str, root: Option<&str>) -> Result<PathBuf> {
        if room.trim().is_empty() {
            return Err(Error::InvalidScope);
        }
        Ok(self
            .directory
            .join(storage_key("draft", [room].into_iter().chain(root))))
    }

    fn sync_directory(&self) -> Result<()> {
        #[cfg(unix)]
        fs::File::open(&self.directory)?.sync_all()?;
        Ok(())
    }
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
