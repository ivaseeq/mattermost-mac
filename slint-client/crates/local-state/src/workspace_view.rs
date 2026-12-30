use crate::{
    Error, LocalState, Result,
    drafts::{persist_file, sync_directory},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

const VIEW_FILE: &str = "workspace-view-v1.json";
const NAME_FILE: &str = "workspace-name-v1";
const MAX_VIEW_BYTES: usize = 2048;
const MAX_NAME_BYTES: usize = 128;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewPosition {
    pub post: Option<String>,
    pub relative_y: f32,
    pub offset: f32,
}

impl ViewPosition {
    fn valid(&self) -> bool {
        self.post.as_deref().is_none_or(valid_id)
            && self.relative_y.is_finite()
            && self.offset.is_finite()
    }
}

/// The last confirmed route and scroll positions for an account. Recheck
/// current access before restoring anything from this record.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceView {
    pub team: String,
    pub room: String,
    pub thread: Option<String>,
    pub context: Option<String>,
    pub channel: ViewPosition,
    pub reply: ViewPosition,
}

impl WorkspaceView {
    fn valid(&self) -> bool {
        valid_id(&self.team)
            && valid_id(&self.room)
            && self.thread.as_deref().is_none_or(valid_id)
            && self.context.as_deref().is_none_or(valid_id)
            && self.channel.valid()
            && self.reply.valid()
    }
}

/// An account-generation-scoped revision. Capture it before authorizing or
/// queueing a save. Reauthorize against a fresh observation after a conflict.
#[derive(Clone, PartialEq, Eq)]
pub struct WorkspaceViewRevision {
    directory: PathBuf,
    generation: String,
    number: u64,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ViewRecord {
    revision: u64,
    view: Option<WorkspaceView>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StoredView {
    Revisioned(ViewRecord),
    Legacy(WorkspaceView),
}

impl LocalState {
    pub fn workspace_view(&self) -> Result<Option<WorkspaceView>> {
        self.workspace_view_state().map(|(view, _)| view)
    }

    /// Read the view and its revision together, including when it is empty.
    pub fn workspace_view_state(&self) -> Result<(Option<WorkspaceView>, WorkspaceViewRevision)> {
        let _lock = self.lock_active()?;
        let record = read_view_record(&self.directory)?;
        Ok((record.view, self.workspace_view_revision(record.revision)))
    }

    /// Recover a malformed regular record as an empty view with a fresh
    /// revision. The caller must authorize a new view before saving it.
    pub fn workspace_view_state_recovering(
        &self,
    ) -> Result<(Option<WorkspaceView>, WorkspaceViewRevision)> {
        let _lock = self.lock_active()?;
        match read_view_record(&self.directory) {
            Ok(record) => Ok((record.view, self.workspace_view_revision(record.revision))),
            Err(Error::InvalidLocalRecord)
                if fs::symlink_metadata(self.directory.join(VIEW_FILE))?.is_file() =>
            {
                let pending = tempfile::Builder::new()
                    .rand_bytes(24)
                    .tempfile_in(&self.directory)?;
                let name = pending
                    .path()
                    .file_name()
                    .ok_or(Error::InvalidLocalRecord)?;
                let digest = Sha256::digest(name.as_encoded_bytes());
                // A corrupt record cannot supply its previous counter. Pick
                // a fresh high counter with room for subsequent increments.
                let revision =
                    (1 << 63) | (u64::from_be_bytes(digest[..8].try_into().unwrap()) >> 2);
                let bytes = serde_json::to_vec(&ViewRecord {
                    revision,
                    view: None,
                })
                .map_err(|_| Error::InvalidLocalRecord)?;
                write_pending_record(pending, &self.directory, VIEW_FILE, &bytes)?;
                Ok((None, self.workspace_view_revision(revision)))
            }
            Err(error) => Err(error),
        }
    }

    /// Store a confirmed view only against the expected revision. A conflict
    /// returns `None` and leaves the current record intact.
    pub fn set_workspace_view(
        &self,
        expected: &WorkspaceViewRevision,
        view: &WorkspaceView,
    ) -> Result<Option<WorkspaceViewRevision>> {
        let _lock = self.lock_active()?;
        if !view.valid() {
            return Err(Error::InvalidLocalRecord);
        }
        let current = read_view_record(&self.directory)?;
        if self.workspace_view_revision(current.revision) != *expected {
            return Ok(None);
        }
        self.replace_workspace_view(current.revision, Some(view.clone()))
            .map(Some)
    }

    /// Fence saves against the expected revision and clear a matching route.
    /// Omit both optional IDs for a team, or just the thread ID for a room.
    /// Returns `None` on a version conflict, or whether a route was cleared
    /// together with the new durable revision. The revision advances even
    /// when the route is absent or outside the revoked scope.
    pub fn clear_workspace_view(
        &self,
        expected: &WorkspaceViewRevision,
        team: &str,
        room: Option<&str>,
        thread: Option<&str>,
    ) -> Result<Option<(bool, WorkspaceViewRevision)>> {
        let _lock = self.lock_active()?;
        if !valid_id(team)
            || !room.is_none_or(valid_id)
            || !thread.is_none_or(valid_id)
            || (thread.is_some() && room.is_none())
        {
            return Err(Error::InvalidScope);
        }
        let current = read_view_record(&self.directory)?;
        if self.workspace_view_revision(current.revision) != *expected {
            return Ok(None);
        }
        let matches = current.view.as_ref().is_some_and(|view| {
            view.team == team
                && room.is_none_or(|room| view.room == room)
                && thread.is_none_or(|thread| view.thread.as_deref() == Some(thread))
        });
        let remaining = if matches { None } else { current.view };
        let revision = self.replace_workspace_view(current.revision, remaining)?;
        Ok(Some((matches, revision)))
    }

    fn workspace_view_revision(&self, number: u64) -> WorkspaceViewRevision {
        WorkspaceViewRevision {
            directory: self.directory.clone(),
            generation: self.generation.clone(),
            number,
        }
    }

    fn replace_workspace_view(
        &self,
        previous: u64,
        view: Option<WorkspaceView>,
    ) -> Result<WorkspaceViewRevision> {
        let revision = previous.checked_add(1).ok_or(Error::InvalidLocalRecord)?;
        let bytes = serde_json::to_vec(&ViewRecord { revision, view })
            .map_err(|_| Error::InvalidLocalRecord)?;
        write_record(&self.directory, VIEW_FILE, &bytes)?;
        Ok(self.workspace_view_revision(revision))
    }

    pub fn workspace_name(&self) -> Result<Option<String>> {
        let _lock = self.lock_active()?;
        let Some(bytes) = read_record(&self.directory.join(NAME_FILE), MAX_NAME_BYTES)? else {
            return Ok(None);
        };
        let name = String::from_utf8(bytes).map_err(|_| Error::InvalidLocalRecord)?;
        if !valid_name(&name) {
            return Err(Error::InvalidLocalRecord);
        }
        Ok((!name.is_empty()).then_some(name))
    }

    /// Set the local display name (up to 128 UTF-8 bytes). Empty resets it.
    pub fn set_workspace_name(&self, name: &str) -> Result<()> {
        let _lock = self.lock_active()?;
        if !valid_name(name) {
            return Err(Error::InvalidLocalRecord);
        }
        if name.is_empty() {
            remove_record(&self.directory, NAME_FILE)?;
            return Ok(());
        }
        write_record(&self.directory, NAME_FILE, name.as_bytes())
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn valid_name(name: &str) -> bool {
    name.len() <= MAX_NAME_BYTES && !name.chars().any(char::is_control)
}

fn read_view_record(directory: &Path) -> Result<ViewRecord> {
    let Some(bytes) = read_record(&directory.join(VIEW_FILE), MAX_VIEW_BYTES)? else {
        return Ok(ViewRecord::default());
    };
    let record = match serde_json::from_slice(&bytes).map_err(|_| Error::InvalidLocalRecord)? {
        StoredView::Revisioned(record) if record.revision != 0 => record,
        StoredView::Legacy(view) => ViewRecord {
            revision: 0,
            view: Some(view),
        },
        StoredView::Revisioned(_) => return Err(Error::InvalidLocalRecord),
    };
    if !record.view.as_ref().is_none_or(WorkspaceView::valid) {
        return Err(Error::InvalidLocalRecord);
    }
    Ok(record)
}

fn read_record(path: &Path, limit: usize) -> Result<Option<Vec<u8>>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Err(Error::InvalidLocalRecord),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let mut bytes = Vec::new();
    File::open(path)?
        .take((limit + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(Error::InvalidLocalRecord);
    }
    Ok(Some(bytes))
}

fn write_record(directory: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    write_pending_record(NamedTempFile::new_in(directory)?, directory, name, bytes)
}

fn write_pending_record(
    mut pending: NamedTempFile,
    directory: &Path,
    name: &str,
    bytes: &[u8],
) -> Result<()> {
    pending.write_all(bytes)?;
    persist_file(pending, &directory.join(name))?;
    sync_directory(directory)
}

fn remove_record(directory: &Path, name: &str) -> Result<bool> {
    match fs::remove_file(directory.join(name)) {
        Ok(()) => {
            sync_directory(directory)?;
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SERVER: &str = "https://fixture.example/a";
    const ACCOUNT: &str = "viewer";

    fn view(team: &str, room: &str) -> WorkspaceView {
        WorkspaceView {
            team: team.into(),
            room: room.into(),
            thread: Some("thread_1".into()),
            context: Some("context-1".into()),
            channel: ViewPosition {
                post: Some("first".into()),
                relative_y: -2.5,
                offset: 160.0,
            },
            reply: ViewPosition {
                post: Some("reply".into()),
                relative_y: 7.25,
                offset: 200.0,
            },
        }
    }

    fn revision(store: &LocalState) -> WorkspaceViewRevision {
        store.workspace_view_state().unwrap().1
    }

    fn save(store: &LocalState, view: &WorkspaceView) -> WorkspaceViewRevision {
        store
            .set_workspace_view(&revision(store), view)
            .unwrap()
            .unwrap()
    }

    fn clear(store: &LocalState, team: &str, room: Option<&str>, thread: Option<&str>) -> bool {
        store
            .clear_workspace_view(&revision(store), team, room, thread)
            .unwrap()
            .unwrap()
            .0
    }

    #[test]
    fn a_save_held_before_revocation_cannot_restore_the_old_room() {
        let base = tempfile::tempdir().unwrap();
        let open = || LocalState::open_at(base.path(), SERVER, ACCOUNT).unwrap();
        let writer = open();
        let revoker = open();
        let revoked = view("team", "revoked");
        let allowed = view("team", "allowed");
        let held = save(&writer, &revoked);
        let (cleared, barrier) = revoker
            .clear_workspace_view(&held, "team", Some("revoked"), None)
            .unwrap()
            .unwrap();
        assert!(cleared);
        assert_eq!(open().workspace_view().unwrap(), None);
        assert!(
            writer
                .set_workspace_view(&held, &revoked)
                .unwrap()
                .is_none()
        );
        assert!(
            revoker
                .set_workspace_view(&barrier, &allowed)
                .unwrap()
                .is_some()
        );
        assert!(
            writer
                .set_workspace_view(&held, &revoked)
                .unwrap()
                .is_none()
        );
        assert_eq!(open().workspace_view().unwrap(), Some(allowed));
    }

    #[test]
    fn a_clear_without_a_matching_record_still_fences_an_queued_save() {
        let base = tempfile::tempdir().unwrap();
        let open = || LocalState::open_at(base.path(), SERVER, ACCOUNT).unwrap();
        let writer = open();
        let empty = revision(&writer);
        let (cleared, barrier) = open()
            .clear_workspace_view(&empty, "team", Some("revoked"), None)
            .unwrap()
            .unwrap();
        assert!(!cleared);
        let store = open();
        assert!(barrier == revision(&store));
        assert!(
            writer
                .set_workspace_view(&empty, &view("team", "revoked"))
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .set_workspace_view(&barrier, &view("team", "allowed"))
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn a_legacy_view_upgrades_atomically_and_a_stale_clear_cannot_remove_a_newer_view() {
        let base = tempfile::tempdir().unwrap();
        let store = LocalState::open_at(base.path(), SERVER, ACCOUNT).unwrap();
        let initial = view("team", "room");
        let path = store.directory.join(VIEW_FILE);
        fs::write(&path, serde_json::to_vec(&initial).unwrap()).unwrap();
        let (saved, expected) = store.workspace_view_state().unwrap();
        assert_eq!(saved, Some(initial.clone()));
        let mut newer = initial;
        newer.channel.offset += 100.;
        let updated = store
            .set_workspace_view(&expected, &newer)
            .unwrap()
            .unwrap();
        assert!(
            store
                .clear_workspace_view(&expected, "team", Some("room"), None)
                .unwrap()
                .is_none()
        );
        assert_eq!(store.workspace_view().unwrap(), Some(newer));
        assert!(
            store
                .clear_workspace_view(&updated, "team", Some("room"), None)
                .unwrap()
                .unwrap()
                .0
        );
        assert!(path.is_file(), "keep the empty revision on disk");
    }

    #[test]
    fn view_and_name_survive_reopen_in_their_own_account_and_files() {
        let base = tempfile::tempdir().unwrap();
        let open = |server, user| LocalState::open_at(base.path(), server, user).unwrap();
        let initial = view("team", "room");
        let store = open(SERVER, ACCOUNT);
        assert_eq!(store.workspace_view().unwrap(), None);
        assert_eq!(store.workspace_name().unwrap(), None);
        store.set_workspace_name("Команда 🦀").unwrap();
        let first_revision = save(&store, &initial);
        drop(store);

        let store = open(SERVER, ACCOUNT);
        assert_eq!(store.workspace_view().unwrap(), Some(initial.clone()));
        assert_eq!(
            store.workspace_name().unwrap().as_deref(),
            Some("Команда 🦀")
        );
        for (server, user) in [(SERVER, "other"), ("https://fixture.example/b", ACCOUNT)] {
            let other = open(server, user);
            assert_eq!(other.workspace_view().unwrap(), None);
            assert_eq!(other.workspace_name().unwrap(), None);
            let other_revision = save(&other, &initial);
            assert!(
                store
                    .set_workspace_view(&other_revision, &initial)
                    .unwrap()
                    .is_none()
            );
            assert!(revision(&store) == first_revision);
        }
        let wire: serde_json::Value =
            serde_json::from_slice(&fs::read(store.directory.join(VIEW_FILE)).unwrap()).unwrap();
        assert_eq!(
            wire["view"],
            serde_json::json!({
                "team":"team","room":"room","thread":"thread_1","context":"context-1",
                "channel":{"post":"first","relative_y":-2.5,"offset":160.0},
                "reply":{"post":"reply","relative_y":7.25,"offset":200.0}
            })
        );
        store.set_workspace_name("").unwrap();
        assert!(!store.directory.join(NAME_FILE).exists());
        assert_eq!(store.workspace_name().unwrap(), None);
        assert_eq!(store.workspace_view().unwrap(), Some(initial));
    }

    #[test]
    fn clearing_a_scope_does_not_remove_a_newer_address_or_name() {
        let base = tempfile::tempdir().unwrap();
        let open = || LocalState::open_at(base.path(), SERVER, ACCOUNT).unwrap();
        let old = open();
        let writer = open();
        let expected = save(&old, &view("team", "old-room"));
        let newer = view("team", "new-room");
        let accepted = writer
            .set_workspace_view(&expected, &newer)
            .unwrap()
            .unwrap();
        writer.set_workspace_name("Current").unwrap();
        assert!(
            old.clear_workspace_view(&expected, "team", Some("old-room"), None)
                .unwrap()
                .is_none()
        );
        assert!(revision(&old) == accepted);
        assert!(!clear(&old, "team", Some("old-room"), None));
        assert!(revision(&old) != accepted);
        assert_eq!(old.workspace_view().unwrap(), Some(newer));
        assert!(!clear(&old, "other-team", Some("new-room"), None));
        assert!(!clear(&old, "team", Some("new-room"), Some("other-thread")));
        assert!(clear(&old, "team", Some("new-room"), Some("thread_1")));
        assert_eq!(old.workspace_view().unwrap(), None);
        assert_eq!(old.workspace_name().unwrap().as_deref(), Some("Current"));

        save(&writer, &view("team", "new-room"));
        assert!(clear(&old, "team", Some("new-room"), None));
        save(&writer, &view("team", "new-room"));
        assert!(clear(&old, "team", None, None));
        assert!(!clear(&old, "team", None, None));
        assert!(matches!(
            old.clear_workspace_view(&revision(&old), "team", None, Some("thread_1")),
            Err(Error::InvalidScope)
        ));
    }

    #[test]
    fn invalid_values_and_records_cannot_replace_valid_data() {
        let base = tempfile::tempdir().unwrap();
        let store = LocalState::open_at(base.path(), SERVER, ACCOUNT).unwrap();
        let valid = view(&"t".repeat(128), "room");
        let name = "🦀".repeat(32);
        let expected = save(&store, &valid);
        store.set_workspace_name(&name).unwrap();

        for invalid in [
            WorkspaceView {
                room: "".into(),
                ..valid.clone()
            },
            WorkspaceView {
                team: "a".repeat(129),
                ..valid.clone()
            },
            WorkspaceView {
                context: Some("https://fixture.example".into()),
                ..valid.clone()
            },
            WorkspaceView {
                thread: Some("../thread".into()),
                ..valid.clone()
            },
            WorkspaceView {
                channel: ViewPosition {
                    relative_y: f32::NAN,
                    ..valid.channel.clone()
                },
                ..valid.clone()
            },
            WorkspaceView {
                reply: ViewPosition {
                    offset: f32::INFINITY,
                    ..valid.reply.clone()
                },
                ..valid.clone()
            },
            WorkspaceView {
                channel: ViewPosition {
                    post: Some("a/post".into()),
                    ..valid.channel.clone()
                },
                ..valid.clone()
            },
        ] {
            assert!(matches!(
                store.set_workspace_view(&expected, &invalid),
                Err(Error::InvalidLocalRecord)
            ));
        }
        for invalid in ["line\nbreak", "null\0byte", &"🦀".repeat(33)] {
            assert!(matches!(
                store.set_workspace_name(invalid),
                Err(Error::InvalidLocalRecord)
            ));
        }
        assert_eq!(store.workspace_view().unwrap(), Some(valid.clone()));
        assert_eq!(store.workspace_name().unwrap(), Some(name));

        let route = store.directory.join(VIEW_FILE);
        let mut extra = serde_json::to_value(&valid).unwrap();
        extra["reply"]["editor"] = "unrecognized".into();
        for invalid in [
            vec![b' '; MAX_VIEW_BYTES + 1],
            serde_json::to_vec(&extra).unwrap(),
            br#"{"team":"team","room":"room","channel":{"relative_y":1e80,"offset":0},"reply":{"relative_y":0,"offset":0}}"#.to_vec(),
        ] {
            fs::write(&route, &invalid).unwrap();
            assert!(matches!(store.workspace_view(), Err(Error::InvalidLocalRecord)));
            assert!(matches!(store.clear_workspace_view(&expected, "team", None, None), Err(Error::InvalidLocalRecord)));
            assert!(matches!(store.set_workspace_view(&expected, &valid), Err(Error::InvalidLocalRecord)));
            assert_eq!(fs::read(&route).unwrap(), invalid);
        }

        fs::write(store.directory.join(NAME_FILE), [0xff]).unwrap();
        assert!(matches!(
            store.workspace_name(),
            Err(Error::InvalidLocalRecord)
        ));
        store.set_workspace_name("Repaired name").unwrap();
        assert_eq!(
            store.workspace_name().unwrap().as_deref(),
            Some("Repaired name")
        );
        assert!(matches!(
            store.workspace_view(),
            Err(Error::InvalidLocalRecord)
        ));
    }

    #[test]
    fn retired_handles_cannot_read_write_or_clear_a_reopened_account() {
        let base = tempfile::tempdir().unwrap();
        let open = || LocalState::open_at(base.path(), SERVER, ACCOUNT).unwrap();
        let mut original = open();
        let stale = open();
        let route = view("team", "room");
        let retired = save(&original, &route);
        original.set_workspace_name("Previous").unwrap();
        original.erase_account().unwrap();
        let fresh = open();
        assert_eq!(fresh.workspace_view().unwrap(), None);
        assert_eq!(fresh.workspace_name().unwrap(), None);
        save(&fresh, &route);
        fresh.set_workspace_name("Current").unwrap();

        assert!(
            fresh
                .set_workspace_view(&retired, &route)
                .unwrap()
                .is_none()
        );
        assert!(
            fresh
                .clear_workspace_view(&retired, "team", Some("room"), None)
                .unwrap()
                .is_none()
        );
        assert!(matches!(stale.workspace_view(), Err(Error::AccountErased)));
        assert!(matches!(stale.workspace_name(), Err(Error::AccountErased)));
        assert!(matches!(
            stale.set_workspace_view(&retired, &view("team", "elsewhere")),
            Err(Error::AccountErased)
        ));
        assert!(matches!(
            stale.clear_workspace_view(&retired, "team", Some("room"), None),
            Err(Error::AccountErased)
        ));
        assert!(matches!(
            stale.set_workspace_name("Outdated"),
            Err(Error::AccountErased)
        ));
        assert!(matches!(
            stale.set_workspace_name(""),
            Err(Error::AccountErased)
        ));
        assert_eq!(fresh.workspace_view().unwrap(), Some(route));
        assert_eq!(fresh.workspace_name().unwrap().as_deref(), Some("Current"));
    }
}
