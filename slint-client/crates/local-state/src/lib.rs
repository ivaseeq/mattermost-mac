//! Persistent drafts, uncertain sends, and OS-backed session resume for Postroom.
//!
//! Calls may block on filesystem IO or an OS credential dialog. Run them off
//! the UI thread. The server argument must be the authenticated client's
//! canonical server URL, including any installation path.

mod appearance;
mod draft_index;
mod drafts;
mod emoji_history;
mod outbox;
mod session;
#[cfg(any(target_os = "macos", test))]
mod window_state;

pub use appearance::{
    AppearancePreferences, AppearanceStore, Density, Language, MessageSize, Theme,
};
pub use draft_index::{DraftAddress, DraftDiscard, DraftListEntry};
pub use drafts::LocalState;
pub use emoji_history::RECENT_EMOJI_LIMIT;
pub use outbox::{CompletedSend, ConfirmedSend, PendingSend};
pub use session::{SavedSession, forget_session, load_session, save_session};
#[cfg(any(target_os = "macos", test))]
pub use window_state::{WindowFrame, WindowStateStore};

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
