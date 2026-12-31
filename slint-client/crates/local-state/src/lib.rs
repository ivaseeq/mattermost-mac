//! Persistent drafts, uncertain sends, and OS-backed session resume for Postroom.
//!
//! Calls may block on filesystem IO or an OS credential dialog. Run them off
//! the UI thread. The server argument must be the authenticated client's
//! canonical server URL, including any installation path.

#[cfg(feature = "native-pilot")]
static PILOT_ROOT: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

#[cfg(feature = "native-pilot")]
pub fn start_native_pilot() -> Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("postroom-native-pilot-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let dir = builder
        .tempdir()
        .map_err(|_| Error::DataDirectoryUnavailable)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = dir
            .path()
            .metadata()
            .map_err(|_| Error::DataDirectoryUnavailable)?
            .permissions()
            .mode();
        if mode & 0o777 != 0o700 {
            return Err(Error::DataDirectoryUnavailable);
        }
    }
    PILOT_ROOT
        .set(dir.path().to_path_buf())
        .map_err(|_| Error::DataDirectoryUnavailable)?;
    Ok(dir)
}

fn profile_dir() -> Option<std::path::PathBuf> {
    #[cfg(feature = "native-pilot")]
    return PILOT_ROOT.get().cloned();
    #[cfg(not(feature = "native-pilot"))]
    directories::ProjectDirs::from("io.github", "ivaseeq", "Postroom")
        .map(|dirs| dirs.data_local_dir().to_path_buf())
}

mod appearance;
mod draft_index;
mod drafts;
mod emoji_history;
mod outbox;
mod session;
#[cfg(any(target_os = "macos", test))]
mod window_state;
mod workspace_view;

pub use appearance::{
    AppearancePreferences, AppearanceStore, Density, Language, MessageSize, Theme,
};
pub use draft_index::{
    DraftAddress, DraftDiscard, DraftListEntry, RetainedDraftRestore, RetainedRestoreReceipt,
};
pub use drafts::LocalState;
pub use emoji_history::RECENT_EMOJI_LIMIT;
pub use outbox::{CompletedSend, ConfirmedSend, PendingSend};
pub use session::{
    SavedSession, SessionCatalog, SessionContinuity, SessionHandle, SessionIndex,
    SessionOnlyHandle, SessionRemoval, forget_session, load_session, save_session,
};
#[cfg(any(target_os = "macos", test))]
pub use window_state::{WindowFrame, WindowStateStore};
pub use workspace_view::{ViewPosition, WorkspaceView, WorkspaceViewRevision};

use std::{fmt, io};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    DataDirectoryUnavailable,
    InvalidScope,
    DraftIo(io::Error),
    AccountErased,
    InvalidLocalRecord,
    InvalidPendingSend,
    PendingSendExists,
    CredentialStoreUnavailable,
    CredentialStoreAccessFailed,
    InvalidSessionRecord,
    SessionSignOutRequired,
    /// A different binding is current. Only an explicit replacement can
    /// disable resume for the returned remembered handle.
    SessionScopeConflict {
        remembered: Option<SessionHandle>,
    },
    /// A session was published by rename, but its durability is unknown.
    /// Reconcile using this exact handle before treating login as session-only.
    SessionCommitUncertain {
        handle: SessionHandle,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DataDirectoryUnavailable => {
                f.write_str("Postroom's local data directory is unavailable.")
            }
            Self::InvalidScope => {
                f.write_str("A server, account, and conversation are required to store drafts.")
            }
            Self::DraftIo(err) => write!(f, "Could not access local drafts: {err}"),
            Self::AccountErased => f.write_str("This account’s local storage was erased."),
            Self::InvalidLocalRecord => {
                f.write_str("Postroom could not read a saved draft or send attempt.")
            }
            Self::InvalidPendingSend => {
                f.write_str("The outgoing message or its destination is invalid.")
            }
            Self::PendingSendExists => {
                f.write_str("A previous send in this conversation is still unconfirmed.")
            }
            Self::CredentialStoreUnavailable => {
                f.write_str("The operating system's credential store is unavailable.")
            }
            Self::CredentialStoreAccessFailed => {
                f.write_str("Could not access Postroom's saved session in the credential store.")
            }
            Self::SessionScopeConflict { .. } => {
                f.write_str("This account already has a different local session binding.")
            }
            Self::SessionCommitUncertain { .. } => {
                f.write_str("Postroom could not confirm that the session was saved.")
            }
            Self::SessionSignOutRequired => {
                f.write_str("Sign out through the session catalog to erase this account.")
            }
            Self::InvalidSessionRecord => {
                f.write_str("Postroom's saved session record is invalid.")
            }
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(value: io::Error) -> Self {
        Self::DraftIo(value)
    }
}

#[cfg(all(test, feature = "native-pilot"))]
#[test]
fn native_pilot_uses_private_data_and_in_memory_credentials() -> Result<()> {
    assert!(SessionCatalog::open().is_err());
    let root = start_native_pilot()?;
    let session = SavedSession {
        server: "http://127.0.0.1:32123/".into(),
        user_id: "fixture".into(),
        token: "synthetic-pilot-token".into(),
        login_session: true,
    };
    let catalog = SessionCatalog::open()?;
    catalog.migrate_legacy()?;
    let handle = catalog.remember(&session)?;
    let reloaded = SessionCatalog::open()?.load(&handle)?;
    assert!(reloaded.is_some_and(|loaded| loaded.token == session.token));
    assert!(matches!(
        load_session(),
        Err(Error::CredentialStoreUnavailable)
    ));
    assert!(root.path().join("sessions-v2/index.json").is_file());
    assert!(
        !std::fs::read_to_string(root.path().join("sessions-v2/index.json"))?
            .contains(&session.token)
    );
    LocalState::open(&session.server, &session.user_id)?.set_draft(
        "room",
        None,
        "synthetic draft",
    )?;
    assert!(root.path().join("drafts-v1").is_dir());
    Ok(())
}
