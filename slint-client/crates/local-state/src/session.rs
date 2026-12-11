use crate::{Error, Result};

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub use native::{forget_session, load_session, save_session};

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
pub fn save_session(_server: &str, _user_id: &str, _token: &str) -> Result<()> {
    Err(Error::CredentialStoreUnavailable)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
pub fn load_session() -> Result<Option<(String, String)>> {
    Err(Error::CredentialStoreUnavailable)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
pub fn forget_session() -> Result<()> {
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod native {
    use super::*;
    use keyring_core::{Entry, Error as KeyringError, api::CredentialStoreApi};
    use serde::{Deserialize, Serialize};
    use std::sync::Mutex;
    use zeroize::{Zeroize, Zeroizing};

    const SERVICE: &str = "io.github.ivaseeq.postroom.session.v1";
    const RESUME: &str = "last-session";
    static SESSION_OPERATION: Mutex<()> = Mutex::new(());

    #[derive(Serialize, Deserialize)]
    struct SessionRecord<S> {
        server: S,
        user_id: S,
        token: S,
    }

    impl<S: AsRef<str>> SessionRecord<S> {
        fn valid(&self) -> bool {
            [&self.server, &self.user_id, &self.token]
                .iter()
                .all(|field| {
                    let field = field.as_ref();
                    !field.trim().is_empty() && !field.chars().any(char::is_control)
                })
        }
    }

    /// Remember the last authenticated session as one replaceable OS credential.
    pub fn save_session(server: &str, user_id: &str, token: &str) -> Result<()> {
        let record = SessionRecord {
            server,
            user_id,
            token,
        };
        if !record.valid() {
            return Err(Error::InvalidSessionRecord);
        }
        with_resume_entry(|entry| save(entry, &record))
    }

    /// Return the stored server URL and token. Store access errors and invalid
    /// records are reported separately from a credential that does not exist.
    pub fn load_session() -> Result<Option<(String, String)>> {
        with_resume_entry(load)
    }

    /// Remove the remembered session after explicit sign-out. Separately call
    /// LocalState::erase_account for that authenticated account's local content.
    pub fn forget_session() -> Result<()> {
        with_resume_entry(forget)
    }

    fn with_resume_entry<T>(operation: impl FnOnce(&Entry) -> Result<T>) -> Result<T> {
        let _operation = SESSION_OPERATION
            .lock()
            .map_err(|_| Error::CredentialStoreAccessFailed)?;
        // Obtain a fresh store handle so an unavailable credential service can
        // recover without restarting the app. No process-wide store override.
        operation(&native_entry(SERVICE)?)
    }

    fn native_entry(service: &str) -> Result<Entry> {
        #[cfg(target_os = "macos")]
        let store = apple_native_keyring_store::keychain::Store::new();
        #[cfg(target_os = "linux")]
        let store = zbus_secret_service_keyring_store::Store::new();
        #[cfg(target_os = "windows")]
        let store = windows_native_keyring_store::Store::new();
        let store = store.map_err(|_| Error::CredentialStoreUnavailable)?;

        #[cfg(target_os = "windows")]
        let modifiers = std::collections::HashMap::from([("persistence", "Local")]);
        #[cfg(target_os = "windows")]
        let modifiers = Some(&modifiers);
        #[cfg(not(target_os = "windows"))]
        let modifiers = None;

        store.build(service, RESUME, modifiers).map_err(store_error)
    }

    fn save(entry: &Entry, record: &SessionRecord<&str>) -> Result<()> {
        let secret =
            Zeroizing::new(serde_json::to_vec(record).map_err(|_| Error::InvalidSessionRecord)?);
        entry.set_secret(&secret).map_err(store_error)
    }

    fn load(entry: &Entry) -> Result<Option<(String, String)>> {
        let secret = match entry.get_secret() {
            Ok(secret) => Zeroizing::new(secret),
            Err(KeyringError::NoEntry) => return Ok(None),
            Err(err) => return Err(store_error(err)),
        };
        decode(&secret).map(Some)
    }

    fn decode(secret: &[u8]) -> Result<(String, String)> {
        let mut record: SessionRecord<String> =
            serde_json::from_slice(secret).map_err(|_| Error::InvalidSessionRecord)?;
        if !record.valid() {
            record.token.zeroize();
            return Err(Error::InvalidSessionRecord);
        }
        Ok((record.server, record.token))
    }

    fn forget(entry: &Entry) -> Result<()> {
        match entry.delete_credential() {
            Ok(()) | Err(KeyringError::NoEntry) => Ok(()),
            Err(err) => Err(store_error(err)),
        }
    }

    fn store_error(err: KeyringError) -> Error {
        // Some keyring error variants carry the undecodable secret bytes. Never
        // expose the underlying diagnostic to the UI, debug output, or logs.
        match err {
            KeyringError::NoDefaultStore => Error::CredentialStoreUnavailable,
            KeyringError::BadEncoding(mut bytes) | KeyringError::BadDataFormat(mut bytes, _) => {
                bytes.zeroize();
                Error::InvalidSessionRecord
            }
            _ => Error::CredentialStoreAccessFailed,
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn invalid_record_diagnostics_do_not_contain_secret() {
            let data = br#"{"server":"https://fixture.example","user_id":"","token":"sensitive-fixture-marker"}"#;
            let error = decode(data).unwrap_err();
            assert!(matches!(error, Error::InvalidSessionRecord));
            assert!(!format!("{error:?} {error}").contains("sensitive-fixture-marker"));
            assert!(matches!(decode(b""), Err(Error::InvalidSessionRecord)));
        }

        #[test]
        fn empty_fields_are_rejected_without_accessing_the_credential_store() {
            assert!(matches!(
                save_session("", "user", "token"),
                Err(Error::InvalidSessionRecord)
            ));
            assert!(matches!(
                save_session("https://fixture.example", "user", " "),
                Err(Error::InvalidSessionRecord)
            ));
            assert!(matches!(
                save_session("https://fixture.example", "user", "token\n"),
                Err(Error::InvalidSessionRecord)
            ));
        }

        #[test]
        #[ignore = "requires an unlocked native credential store; uses a separate disposable item"]
        fn native_credential_round_trip() -> Result<()> {
            let namespace = tempfile::Builder::new()
                .prefix("postroom-keyring-")
                .tempdir()?;
            let suffix = namespace
                .path()
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or(Error::InvalidSessionRecord)?;
            let service = format!("{SERVICE}.test.{suffix}");
            let create = || native_entry(&service);
            struct Cleanup(Entry);
            impl Drop for Cleanup {
                fn drop(&mut self) {
                    let _ = forget(&self.0);
                }
            }
            let _cleanup = Cleanup(create()?);
            assert!(load(&create()?)?.is_none());
            let first = SessionRecord {
                server: "https://fixture.example/chat",
                user_id: "one",
                token: "synthetic-token-for-account-one",
            };
            save(&create()?, &first)?;
            let Some((server, token)) = load(&create()?)? else {
                panic!("the first credential could not be read");
            };
            assert_eq!(server, first.server);
            assert!(token == first.token, "the first token must match");

            let second = SessionRecord {
                server: "http://127.0.0.1:8065/other",
                user_id: "two",
                token: "synthetic-token-for-account-two",
            };
            save(&create()?, &second)?;
            let Some((server, token)) = load(&create()?)? else {
                panic!("the replacement credential could not be read");
            };
            assert_eq!(server, second.server);
            assert!(token == second.token, "the replacement token must match");

            forget(&create()?)?;
            forget(&create()?)?;
            assert!(load(&create()?)?.is_none());
            Ok(())
        }
    }
}
