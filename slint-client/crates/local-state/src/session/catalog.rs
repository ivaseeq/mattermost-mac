use super::{SavedSession, valid_fields};
use crate::{
    DraftAddress, Error, LocalState, Result, RetainedDraftRestore, RetainedRestoreReceipt,
    drafts::{
        DraftErasure, SessionFenceFailure, create_private_dir, lock_storage, persist_file,
        storage_key, sync_directory,
    },
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
};
use tempfile::{Builder, NamedTempFile};
use zeroize::Zeroizing;

const INDEX: &str = "index.json";

/// Identity of one remembered authentication generation. Keep the handle that
/// originally issued a request when processing logout, expiry or a late 401.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct SessionHandle {
    account: String,
    generation: String,
}

impl SessionHandle {
    /// Stable across reauthentication of the same server and user.
    pub fn account_key(&self) -> &str {
        &self.account
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    fn credential_key(&self) -> String {
        format!("{}.{}", self.account, self.generation)
    }

    fn valid(&self) -> bool {
        [&self.account, &self.generation]
            .into_iter()
            .all(|key| key.len() == 64 && key.bytes().all(|c| c.is_ascii_hexdigit()))
    }

    fn matches(&self, session: &SavedSession) -> bool {
        self.matches_scope(&session.server, &session.user_id)
    }

    fn matches_scope(&self, server: &str, user_id: &str) -> bool {
        self.account == storage_key("session-account-v2", [server, user_id])
    }
}

/// Opaque local-data binding obtained after manual authentication. This is
/// never a resume handle and carries no token. Obtain a new binding after an
/// application restart, after verifying the account again.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionOnlyHandle(SessionHandle);

/// Evidence captured while a remembered generation is still current.
#[derive(Clone)]
pub struct SessionContinuity {
    root: PathBuf,
    account: String,
    sign_outs: HashSet<SessionHandle>,
}

/// Ordered account handles and remembered selection, read together under lock.
pub struct SessionIndex {
    pub profiles: Vec<SessionHandle>,
    pub active: Option<SessionHandle>,
    /// Changes on every explicit selection, even if the same handle is chosen.
    pub active_revision: u64,
}

#[derive(Debug, Eq, PartialEq)]
pub enum SessionRemoval {
    Stale,
    Removed,
    /// The handle is already unlinked. Retry disk or credential cleanup.
    CleanupPending,
}

/// Versioned index for OS-backed sessions. All IO may block. Keep this off
/// the UI thread. The catalog holds no live tokens and provides no disk fallback.
pub struct SessionCatalog {
    root: PathBuf,
    credentials: Box<dyn Credentials>,
    #[cfg(test)]
    fail_sync_after_rename: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    fail_sync_retry: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    fail_replace_before_rename: std::sync::atomic::AtomicUsize,
}

impl SessionCatalog {
    pub fn open() -> Result<Self> {
        let root = crate::profile_dir().ok_or(Error::DataDirectoryUnavailable)?;
        Ok(Self {
            root: root.join("sessions-v2"),
            #[cfg(not(feature = "native-pilot"))]
            credentials: Box::new(NativeCredentials),
            #[cfg(feature = "native-pilot")]
            credentials: Box::new(PilotCredentials),
            #[cfg(test)]
            fail_sync_after_rename: 0.into(),
            #[cfg(test)]
            fail_sync_retry: false.into(),
            #[cfg(test)]
            fail_replace_before_rename: 0.into(),
        })
    }

    /// Run before remembering a new profile. Can be retried after an interrupted
    /// import or a temporary error. Once complete, V1 is never imported again.
    /// Run with V1 clients closed. They do not use the V2 interprocess lock.
    pub fn migrate_legacy(&self) -> Result<()> {
        let (_lock, mut index) = self.read()?;
        self.migrate_locked(&mut index, None)?
    }

    // Keep failures writing the imported credential separate from catalog and
    // readback failures, just as when writing a newly verified login.
    fn migrate_locked(
        &self,
        index: &mut Index,
        promote: Option<&SessionOnlyHandle>,
    ) -> Result<Result<()>> {
        if index.migrated {
            return Ok(Ok(()));
        }

        if let Some(handle) = index.staged.clone() {
            if let Some(session) = self.load_credential(&handle)? {
                let session = SecretSession(session);
                if !index.suppresses_legacy(&handle.account)
                    && !index.can_promote_legacy(&handle.account, promote)?
                    && self.credentials.consume_legacy(&session.0)?
                {
                    return self.publish_import(index, handle).map(Ok);
                }
            }
            // Retain an interrupted or deliberately skipped import for
            // physical cleanup. It never becomes reachable as a profile.
            Self::retire_stage(index);
            self.persist(index)?;
        }

        let Some(session) = self.credentials.legacy()? else {
            index.migrated = true;
            return self.persist(index).map(Ok);
        };
        let session = SecretSession(session);
        let account = account_key(&session.0);
        if index.suppresses_legacy(&account) || index.can_promote_legacy(&account, promote)? {
            // The exact account is signed out, or an explicit promotion will
            // replace it using fresh authentication. Suppress resume before
            // attempting physical deletion or writing the new credential.
            index.legacy_cleanup = Some(account);
            index.migrated = true;
            return self.persist(index).map(Ok);
        }
        let handle = match self.stage(index, &session.0)? {
            Ok(handle) => handle,
            Err(write_error) => return Ok(Err(write_error)),
        };
        if !self.credentials.consume_legacy(&session.0)? {
            Self::retire_stage(index);
            self.persist(index)?;
            return Err(Error::CredentialStoreAccessFailed);
        }
        self.publish_import(index, handle).map(Ok)
    }

    /// Explicit manual recovery when the V1 credential is structurally invalid.
    /// Verify the error under lock. Leave V1 alone and prevent any V2 reimport.
    /// An unavailable or inaccessible store remains a retryable migration error.
    pub fn skip_invalid_legacy(&self) -> Result<bool> {
        let (_lock, mut index) = self.read()?;
        if index.migrated {
            return Ok(false);
        }
        match self.credentials.legacy() {
            Err(Error::InvalidSessionRecord) => {}
            Err(error) => return Err(error),
            Ok(saved) => {
                let _secret = saved.map(SecretSession);
                return Ok(false);
            }
        }
        Self::retire_stage(&mut index);
        index.migrated = true;
        self.persist(&index)?;
        Ok(true)
    }

    pub fn index(&self) -> Result<SessionIndex> {
        let (_lock, index) = self.read()?;
        Ok(SessionIndex {
            profiles: index.profiles,
            active: index.active,
            active_revision: index.active_revision,
        })
    }

    /// Capture the explicit sign-outs for a current remembered generation.
    /// The caller must already have verified the account identity.
    pub fn continuity(&self, handle: &SessionHandle) -> Result<Option<SessionContinuity>> {
        let (_lock, index) = self.read()?;
        if !index.profiles.contains(handle) {
            return Ok(None);
        }
        self.capture_continuity(&index, handle).map(Some)
    }

    fn capture_continuity(
        &self,
        index: &Index,
        handle: &SessionHandle,
    ) -> Result<SessionContinuity> {
        Ok(SessionContinuity {
            root: self.root.canonicalize()?,
            account: handle.account.clone(),
            sign_outs: index.explicit_sign_outs(&handle.account),
        })
    }

    /// Check a current remembered generation against the captured sign-outs.
    /// A read error leaves continuity unknown. This does not verify a credential
    /// or reserve the generation against subsequent catalog changes.
    pub fn confirms_continuity(
        &self,
        continuity: &SessionContinuity,
        handle: &SessionHandle,
    ) -> Result<bool> {
        let (_lock, index) = self.read()?;
        self.confirms_continuity_locked(&index, continuity, handle)
    }

    fn confirms_continuity_locked(
        &self,
        index: &Index,
        continuity: &SessionContinuity,
        handle: &SessionHandle,
    ) -> Result<bool> {
        Ok(handle.account == continuity.account
            && index.profiles.contains(handle)
            && self.root.canonicalize()? == continuity.root
            && index.explicit_sign_outs(&handle.account) == continuity.sign_outs)
    }

    /// Restore text to an empty editor of the currently selected account.
    /// The caller checks server access and settles in-memory edits first.
    /// `SyncUnconfirmed` means the draft rename succeeded before sync failed.
    pub fn restore_retained_draft(
        &self,
        continuity: &SessionContinuity,
        handle: &SessionHandle,
        active_revision: u64,
        state: &LocalState,
        address: &DraftAddress,
        text: &str,
    ) -> Result<RetainedDraftRestore> {
        let (_lock, index) = self.read()?;
        if !self.restore_selection_is_current(&index, continuity, handle, active_revision, state)? {
            return Ok(RetainedDraftRestore::Stale);
        }
        state.restore_empty_draft(handle, active_revision, &continuity.root, address, text)
    }

    /// Confirm only the published file captured by the receipt, without
    /// rewriting the draft. The caller must recheck server access first.
    pub fn confirm_retained_restore(
        &self,
        continuity: &SessionContinuity,
        state: &LocalState,
        receipt: &RetainedRestoreReceipt,
    ) -> Result<RetainedDraftRestore> {
        let (_lock, index) = self.read()?;
        if receipt.catalog_root != continuity.root
            || !self.restore_selection_is_current(
                &index,
                continuity,
                &receipt.handle,
                receipt.active_revision,
                state,
            )?
        {
            return Ok(RetainedDraftRestore::Stale);
        }
        state.confirm_empty_draft_restore(receipt)
    }

    fn restore_selection_is_current(
        &self,
        index: &Index,
        continuity: &SessionContinuity,
        handle: &SessionHandle,
        active_revision: u64,
        state: &LocalState,
    ) -> Result<bool> {
        Ok(index.active.as_ref() == Some(handle)
            && index.active_revision == active_revision
            && self.confirms_continuity_locked(index, continuity, handle)?
            && state.is_remembered_session_at(self.base(), handle)?)
    }

    /// Load this exact generation. Missing and retired credentials return None,
    /// while denied or unavailable credential access surfaces an error.
    pub fn load(&self, handle: &SessionHandle) -> Result<Option<SavedSession>> {
        let (_lock, index) = self.read()?;
        if !index.profiles.contains(handle) {
            return Ok(None);
        }
        self.load_credential(handle)
    }

    /// Claim a token-free draft/outbox binding after successful manual
    /// authentication and /users/me. No credential-store IO is needed.
    /// Supplying an exact remembered handle explicitly disables its resume
    /// while preserving local work. Never pass it without user intent to
    /// replace that remembered login. A new manual login supersedes an
    /// abandoned session-only binding, including after a restart.
    pub fn begin_session_only(
        &self,
        server: &str,
        user_id: &str,
        replace: Option<&SessionHandle>,
    ) -> Result<SessionOnlyHandle> {
        if !valid_fields(server, user_id, "verified") {
            return Err(Error::InvalidSessionRecord);
        }
        let (_lock, mut index) = self.read()?;
        let account = storage_key("session-account-v2", [server, user_id]);
        let remembered = index
            .profiles
            .iter()
            .position(|handle| handle.account == account);
        let current = remembered.map(|position| &index.profiles[position]);
        if replace != current {
            return Err(Error::SessionScopeConflict {
                remembered: current.cloned(),
            });
        }
        self.finish_erasures(&mut index, |handle| handle.account == account)?;
        let handle = self.new_handle(account)?;
        if let Some(position) = remembered {
            let prior = index.profiles.remove(position);
            index.retired.push(prior.clone());
            if index.active.as_ref() == Some(&prior) {
                index.select(None)?;
            }
        }
        if index.migrated
            && index
                .staged
                .as_ref()
                .is_some_and(|old| old.account == handle.account)
        {
            Self::retire_stage(&mut index);
        }
        index
            .session_only
            .retain(|old| old.account != handle.account);
        LocalState::bind_existing_session(self.base(), server, user_id, &handle.generation)?;
        index.session_only.push(handle.clone());
        self.persist(&index)?;
        Ok(SessionOnlyHandle(handle))
    }

    /// Open or reopen the writer for this verified, current local-only binding.
    /// This reads no credential and cannot resume or select an account.
    pub fn open_session_only_local_state(
        &self,
        handle: &SessionOnlyHandle,
        server: &str,
        user_id: &str,
    ) -> Result<Option<LocalState>> {
        let (_lock, index) = self.read()?;
        if !index.session_only.contains(&handle.0) || !handle.0.matches_scope(server, user_id) {
            return Ok(None);
        }
        // This binding may still be current after an interrupted promotion has
        // advanced the draft generation. Open the marker without rebinding it.
        LocalState::open_for_session(self.base(), server, user_id).map(Some)
    }

    /// Explicitly remember the currently authenticated session after the OS
    /// store returns. Compare the exact local-only binding. A matching older
    /// V1 login can no longer resume. A different V1 account migrates normally.
    pub fn remember_session_only(
        &self,
        handle: &SessionOnlyHandle,
        session: &SavedSession,
    ) -> Result<SessionHandle> {
        if !valid_fields(&session.server, &session.user_id, &session.token)
            || !handle.0.matches(session)
        {
            return Err(Error::InvalidSessionRecord);
        }
        let (_lock, mut index) = self.read()?;
        if !index.session_only.contains(&handle.0) {
            return Err(Error::SessionScopeConflict {
                remembered: index
                    .profiles
                    .iter()
                    .find(|saved| saved.account == handle.0.account)
                    .cloned(),
            });
        }
        self.migrate_locked(&mut index, Some(handle))??;
        self.remember_locked(index, session, SessionFenceFailure::KeepFenced)?
    }

    /// Explicitly sign out the exact local-only binding and erase its local
    /// work. CleanupPending can include an unseen V1 credential. Run migration
    /// and retry_cleanup after the OS store returns.
    pub fn sign_out_session_only(
        &self,
        handle: &SessionOnlyHandle,
        server: &str,
        user_id: &str,
    ) -> Result<SessionRemoval> {
        if !handle.0.matches_scope(server, user_id) {
            return Ok(SessionRemoval::Stale);
        }
        self.remove(&handle.0, Some((server, user_id)), true)
    }

    /// Persist a verified session with the authenticated client's canonical server
    /// URL and /users/me ID. A replacement preserves account position and updates
    /// its selection if active. A new profile leaves selection to set_active.
    /// On SessionCommitUncertain, retain its exact handle and reconcile via
    /// load (or explicitly forget/sign out). An IO error during reconciliation
    /// leaves the outcome unknown. Other failures leave the candidate unpublished.
    /// The draft generation may have advanced before publication failed. If the
    /// previous handle is still current, reopen its writer through the catalog.
    pub fn remember(&self, session: &SavedSession) -> Result<SessionHandle> {
        if !valid_fields(&session.server, &session.user_id, &session.token) {
            return Err(Error::InvalidSessionRecord);
        }
        let (_lock, index) = self.read()?;
        if index
            .session_only
            .iter()
            .any(|handle| handle.matches(session))
        {
            return Err(Error::SessionScopeConflict { remembered: None });
        }
        self.remember_locked(index, session, SessionFenceFailure::KeepFenced)?
    }

    /// Remember a verified manual login, including promotion of an existing
    /// local-only binding for this account. None means the OS credential write
    /// failed before publication. Other failures keep their original result.
    pub fn remember_manual_login(&self, session: &SavedSession) -> Result<Option<SessionHandle>> {
        if !valid_fields(&session.server, &session.user_id, &session.token) {
            return Err(Error::InvalidSessionRecord);
        }
        let (_lock, mut index) = self.read()?;
        let temporary = index
            .session_only
            .iter()
            .find(|handle| handle.matches(session))
            .cloned()
            .map(SessionOnlyHandle);
        let outcome = match self.migrate_locked(&mut index, temporary.as_ref())? {
            Ok(()) => self.remember_locked(index, session, SessionFenceFailure::KeepFenced)?,
            Err(write_error) => Err(write_error),
        };
        match outcome {
            Ok(handle) => Ok(Some(handle)),
            Err(Error::CredentialStoreUnavailable | Error::CredentialStoreAccessFailed) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Add a second account while the observed source is still the sole
    /// remembered account. Add must never replace an existing account binding.
    pub fn remember_new_for_switch(
        &self,
        session: &SavedSession,
        expected: &SessionHandle,
        revision: u64,
    ) -> Result<Option<SessionHandle>> {
        if !valid_fields(&session.server, &session.user_id, &session.token) {
            return Err(Error::InvalidSessionRecord);
        }
        let (_lock, index) = self.read()?;
        if index.active.as_ref() != Some(expected) || index.active_revision != revision {
            return Ok(None);
        }
        if let Some(remembered) = index.profiles.iter().find(|handle| handle.matches(session)) {
            return Err(Error::SessionScopeConflict {
                remembered: Some(remembered.clone()),
            });
        }
        if index
            .session_only
            .iter()
            .any(|handle| handle.matches(session))
        {
            return Err(Error::SessionScopeConflict { remembered: None });
        }
        if index.profiles.as_slice() != std::slice::from_ref(expected) {
            return Ok(None);
        }
        self.remember_locked(index, session, SessionFenceFailure::KeepFenced)?
            .map(Some)
    }

    /// Replace the exact selected generation after its credential is rejected
    /// and the same account has authenticated again. Keep the draft and outbox.
    pub fn replace_selected_after_reauth(
        &self,
        session: &SavedSession,
        expected: &SessionHandle,
        revision: u64,
    ) -> Result<Option<SessionHandle>> {
        if !valid_fields(&session.server, &session.user_id, &session.token) {
            return Err(Error::InvalidSessionRecord);
        }
        let (_lock, index) = self.read()?;
        if index.active.as_ref() != Some(expected)
            || index.active_revision != revision
            || !index.profiles.contains(expected)
            || !expected.matches(session)
        {
            return Ok(None);
        }
        // A pre-publication failure leaves the exact selected session in
        // place. Its live writer can continue without reopening the editor.
        self.remember_locked(index, session, SessionFenceFailure::RestorePrevious)?
            .map(Some)
    }

    fn remember_locked(
        &self,
        mut index: Index,
        session: &SavedSession,
        on_publish_failure: SessionFenceFailure,
    ) -> Result<Result<SessionHandle>> {
        if !index.migrated {
            return Err(Error::CredentialStoreAccessFailed);
        }
        let account = account_key(session);
        self.finish_erasures(&mut index, |handle| handle.account == account)?;
        Self::retire_stage(&mut index);
        let handle = match self.stage(&mut index, session)? {
            Ok(handle) => handle,
            Err(write_error) => return Ok(Err(write_error)),
        };
        let previous = index
            .profiles
            .iter_mut()
            .find(|old| old.account == handle.account);
        if let Some(previous) = previous {
            let previous = std::mem::replace(previous, handle.clone());
            if index.active.as_ref() == Some(&previous) {
                index.select(Some(handle.clone()))?;
            }
            index.retired.push(previous);
        } else {
            index.profiles.push(handle.clone());
        }
        index.staged = None;
        // A newly remembered owner supersedes any open writer for this account.
        // Draft and outbox contents stay in the same directory.
        index
            .session_only
            .retain(|old| old.account != handle.account);
        LocalState::publish_with_session_fence(
            self.base(),
            &session.server,
            &session.user_id,
            &handle.generation,
            on_publish_failure,
            || self.replace_index(&index),
        )?;
        if self.sync_index().is_err() && self.retry_index_sync().is_err() {
            return Err(Error::SessionCommitUncertain { handle });
        }
        // Publication already succeeded. Retire the superseded secret when the
        // store permits it, without turning a successful replacement into failure.
        let _ = self.cleanup(&mut index, |_| true);
        Ok(Ok(handle))
    }

    /// Persist the selection only if the exact handle is still current.
    pub fn set_active(&self, handle: &SessionHandle) -> Result<bool> {
        let (_lock, mut index) = self.read()?;
        if !index.profiles.contains(handle) {
            return Ok(false);
        }
        index.select(Some(handle.clone()))?;
        self.persist(&index)?;
        Ok(true)
    }

    /// Select this exact generation only if the observed resume choice is current.
    pub fn set_active_if(
        &self,
        target: &SessionHandle,
        expected: Option<&SessionHandle>,
        revision: u64,
    ) -> Result<bool> {
        let (_lock, mut index) = self.read()?;
        if index.active.as_ref() != expected
            || index.active_revision != revision
            || !index.profiles.contains(target)
        {
            return Ok(false);
        }
        index.select(Some(target.clone()))?;
        self.persist(&index)?;
        Ok(true)
    }

    /// Clear the observed resume selection for a current session-only binding.
    /// Retry the same binding and snapshot after an uncertain directory sync.
    pub fn clear_active_if(
        &self,
        binding: &SessionOnlyHandle,
        expected: Option<&SessionHandle>,
        revision: u64,
    ) -> Result<bool> {
        let (_lock, mut index) = self.read()?;
        if !index.session_only.contains(&binding.0) {
            return Ok(false);
        }
        // read() has synced the directory under this lock. The receipt is
        // usable only until the next selection and only by its original binding.
        if let Some(receipt) = &index.selection_clear
            && receipt.binding == binding.0
            && Some(&receipt.previous) == expected
            && revision.checked_add(1) == Some(index.active_revision)
        {
            return Ok(true);
        }
        if index.active.as_ref() != expected || index.active_revision != revision {
            return Ok(false);
        }
        if let Some(previous) = index.active.clone() {
            index.select(None)?;
            index.selection_clear = Some(SelectionClear {
                binding: binding.0.clone(),
                previous,
            });
            self.persist(&index)?;
        }
        Ok(true)
    }

    /// Compare the observed order before applying a full permutation. A
    /// concurrent add, forget, replacement or reorder makes the request stale.
    pub fn reorder(&self, expected: &[SessionHandle], order: &[SessionHandle]) -> Result<bool> {
        let (_lock, mut index) = self.read()?;
        if index.profiles != expected {
            return Ok(false);
        }
        if order.len() != expected.len()
            || order.iter().collect::<HashSet<_>>() != expected.iter().collect()
        {
            return Err(Error::InvalidSessionRecord);
        }
        if order != expected {
            index.profiles = order.to_vec();
            self.persist(&index)?;
        }
        Ok(true)
    }

    /// Forget exactly this generation, leaving drafts and pending sends intact.
    /// Retry an ambiguous IO failure with the original handle. A durable
    /// receipt distinguishes an already committed removal from a stale handle.
    /// An explicit sign-out must use sign_out even when retried.
    pub fn forget(&self, handle: &SessionHandle) -> Result<SessionRemoval> {
        self.remove(handle, None, false)
    }

    /// Retire the exact generation created by Add only while its original
    /// selection is unchanged. A selection made by another process, including
    /// a subsequent return to the source, wins over cancellation.
    pub fn forget_unaccepted_add(
        &self,
        handle: &SessionHandle,
        source: &SessionHandle,
        revision: u64,
    ) -> Result<SessionRemoval> {
        let (_lock, index) = self.read()?;
        if handle == source
            || index.active.as_ref() != Some(source)
            || index.active_revision != revision
        {
            return Ok(SessionRemoval::Stale);
        }
        self.remove_locked(index, handle, None, false)
    }

    /// Open local data for a currently remembered, verified account. Use this
    /// for each remembered worker and draft writer, including after reauth.
    /// All remembered workers must use this entry point before writing drafts.
    pub fn open_local_state(
        &self,
        handle: &SessionHandle,
        server: &str,
        user_id: &str,
    ) -> Result<Option<LocalState>> {
        let (_lock, mut index) = self.read()?;
        self.open_remembered_state(&mut index, handle, server, user_id)
    }

    /// Open a remembered writer's storage and capture continuity under the same
    /// catalog lock. Keep the evidence with the authenticated worker so expiry
    /// need not take a new snapshot. Recheck it before recovering retained input.
    pub fn open_local_state_with_continuity(
        &self,
        handle: &SessionHandle,
        server: &str,
        user_id: &str,
    ) -> Result<Option<(LocalState, SessionContinuity)>> {
        let (_lock, mut index) = self.read()?;
        let Some(state) = self.open_remembered_state(&mut index, handle, server, user_id)? else {
            return Ok(None);
        };
        let continuity = self.capture_continuity(&index, handle)?;
        Ok(Some((state, continuity)))
    }

    fn open_remembered_state(
        &self,
        index: &mut Index,
        handle: &SessionHandle,
        server: &str,
        user_id: &str,
    ) -> Result<Option<LocalState>> {
        if !index.profiles.contains(handle) || !handle.matches_scope(server, user_id) {
            return Ok(None);
        }
        self.finish_erasures(index, |retired| retired.account == handle.account)?;
        LocalState::open_for_remembered_session(self.base(), handle, server, user_id).map(Some)
    }

    /// Explicit sign-out of a remembered generation. Unlink the session and
    /// journal its exact draft generation before erasing. The verified scope
    /// is needed even if the OS credential has become unreadable.
    /// Server logout remains the caller's responsibility.
    pub fn sign_out(
        &self,
        handle: &SessionHandle,
        server: &str,
        user_id: &str,
    ) -> Result<SessionRemoval> {
        if !handle.matches_scope(server, user_id) {
            return Ok(SessionRemoval::Stale);
        }
        self.remove(handle, Some((server, user_id)), false)
    }

    fn remove(
        &self,
        handle: &SessionHandle,
        scope: Option<(&str, &str)>,
        session_only: bool,
    ) -> Result<SessionRemoval> {
        let (_lock, index) = self.read()?;
        self.remove_locked(index, handle, scope, session_only)
    }

    fn remove_locked(
        &self,
        mut index: Index,
        handle: &SessionHandle,
        scope: Option<(&str, &str)>,
        session_only: bool,
    ) -> Result<SessionRemoval> {
        let bindings = if session_only {
            &mut index.session_only
        } else {
            &mut index.profiles
        };
        let position = bindings.iter().position(|saved| saved == handle);
        let retrying = position.is_none();
        if let Some(position) = position {
            index.removed.push(RemovalReceipt {
                handle: bindings.remove(position),
                sign_out: scope.is_some(),
                session_only,
                erasure: scope.map(|(server, user_id)| {
                    LocalState::capture_erasure(self.base(), server, user_id)
                }),
            });
            if !session_only {
                index.retired.push(handle.clone());
            }
            if index.active.as_ref() == Some(handle) {
                index.select(None)?;
            }
            self.persist(&index)?;
        } else {
            let Some(position) = index.removed.iter().position(|receipt| {
                &receipt.handle == handle && receipt.session_only == session_only
            }) else {
                return Ok(SessionRemoval::Stale);
            };
            if let Some((server, user_id)) = scope {
                if !index.removed[position].sign_out {
                    let newer_generation = index
                        .profiles
                        .iter()
                        .chain(&index.session_only)
                        .any(|saved| saved.account == handle.account)
                        || index.removed[position + 1..]
                            .iter()
                            .any(|receipt| receipt.handle.account == handle.account);
                    if newer_generation {
                        return Ok(SessionRemoval::Stale);
                    }
                    let receipt = &mut index.removed[position];
                    receipt.sign_out = true;
                    receipt.erasure =
                        Some(LocalState::capture_erasure(self.base(), server, user_id));
                    self.persist(&index)?;
                }
            }
        }

        if scope.is_some()
            && self
                .finish_erasures(&mut index, |retired| retired == handle)
                .is_err()
        {
            return Ok(SessionRemoval::CleanupPending);
        }
        if let Some(position) = index.retired.iter().position(|retired| retired == handle) {
            if self.credentials.delete(handle).is_err() {
                return Ok(SessionRemoval::CleanupPending);
            }
            index.retired.remove(position);
            if self.persist(&index).is_err() {
                return Ok(SessionRemoval::CleanupPending);
            }
        }
        if retrying
            && session_only
            && scope.is_some()
            && self.finish_temporary_sign_out(&mut index, handle).is_err()
        {
            return Ok(SessionRemoval::CleanupPending);
        }
        if scope.is_some()
            && (index.legacy_cleanup.as_ref() == Some(&handle.account)
                || (session_only
                    && (!index.migrated
                        || index
                            .retired
                            .iter()
                            .any(|retired| retired.account == handle.account))))
        {
            return Ok(SessionRemoval::CleanupPending);
        }
        Ok(SessionRemoval::Removed)
    }

    fn finish_temporary_sign_out(&self, index: &mut Index, handle: &SessionHandle) -> Result<()> {
        // The exact sign-out receipt is durable. Migration can suppress its V1
        // account and preserve a different V1 account without selecting it.
        self.migrate_locked(index, None)??;
        if index.legacy_cleanup.as_ref() == Some(&handle.account) {
            self.cleanup_legacy(index)?;
        }
        self.cleanup(index, |retired| retired.account == handle.account)
    }

    /// Retry deletion of retired credentials, interrupted ordinary writes and
    /// journaled sign-outs. Use migrate_legacy for an interrupted V1 import.
    pub fn retry_cleanup(&self) -> Result<()> {
        let (_lock, mut index) = self.read()?;
        if index.migrated && index.staged.is_some() {
            Self::retire_stage(&mut index);
            self.persist(&index)?;
        }
        self.finish_erasures(&mut index, |_| true)?;
        self.cleanup(&mut index, |_| true)?;
        self.cleanup_legacy(&mut index)
    }

    fn cleanup_legacy(&self, index: &mut Index) -> Result<()> {
        let Some(account) = &index.legacy_cleanup else {
            return Ok(());
        };
        // An explicit attempt to remember can fail after migration has
        // fenced the old V1 login. Keep that credential untouched while the
        // verified local-only binding is still active and unsigned-out.
        if !index.suppresses_legacy(account)
            && index
                .session_only
                .iter()
                .any(|handle| &handle.account == account)
        {
            return Ok(());
        }
        if let Some(session) = self.credentials.legacy()? {
            let session = SecretSession(session);
            if account_key(&session.0) == *account
                && !self.credentials.consume_legacy(&session.0)?
            {
                return Err(Error::CredentialStoreAccessFailed);
            }
        }
        index.legacy_cleanup = None;
        self.persist(index)
    }

    fn finish_erasures(
        &self,
        index: &mut Index,
        matches: impl Fn(&SessionHandle) -> bool,
    ) -> Result<()> {
        let mut changed = false;
        for receipt in index
            .removed
            .iter_mut()
            .filter(|receipt| matches(&receipt.handle))
        {
            if let Some(erasure) = &receipt.erasure {
                erasure.complete(self.base())?;
                receipt.erasure = None;
                changed = true;
            }
        }
        if changed {
            self.persist(index)?;
        }
        Ok(())
    }

    fn base(&self) -> &Path {
        self.root
            .parent()
            .expect("sessions-v2 has a data directory")
    }

    fn read(&self) -> Result<(File, Index)> {
        create_private_dir(&self.root)?;
        let lock = lock_storage(&self.root)?;
        // Fence any prior rename whose directory sync did not complete before
        // using its result to remove a credential from the system store.
        sync_directory(&self.root)?;
        // The app-data directory may also have been created on this launch.
        for parent in self.root.ancestors().skip(1).take(2) {
            sync_directory(parent)?;
        }
        let index = match fs::read(self.root.join(INDEX)) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| Error::InvalidSessionRecord)?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => Index::default(),
            Err(err) => return Err(err.into()),
        };
        if !index.valid() {
            return Err(Error::InvalidSessionRecord);
        }
        Ok((lock, index))
    }

    fn persist(&self, index: &Index) -> Result<()> {
        self.replace_index(index)?;
        self.sync_index()
    }

    fn replace_index(&self, index: &Index) -> Result<()> {
        let mut file = NamedTempFile::new_in(&self.root)?;
        let bytes = serde_json::to_vec(index).map_err(|_| Error::InvalidSessionRecord)?;
        file.write_all(&bytes)?;
        #[cfg(test)]
        if self.fail_replace_before_rename.fetch_update(
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
            |remaining| remaining.checked_sub(1),
        ) == Ok(1)
        {
            return Err(io::Error::other("fixture index replacement failed before rename").into());
        }
        persist_file(file, &self.root.join(INDEX))
    }

    fn sync_index(&self) -> Result<()> {
        #[cfg(test)]
        if self.fail_sync_after_rename.fetch_update(
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
            |remaining| remaining.checked_sub(1),
        ) == Ok(1)
        {
            return Err(io::Error::other("fixture directory sync failed after rename").into());
        }
        sync_directory(&self.root)
    }

    fn retry_index_sync(&self) -> Result<()> {
        #[cfg(test)]
        if self
            .fail_sync_retry
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(io::Error::other("fixture directory sync retry failed").into());
        }
        sync_directory(&self.root)
    }

    fn new_handle(&self, account: String) -> Result<SessionHandle> {
        let marker = Builder::new().rand_bytes(32).tempfile_in(&self.root)?;
        let name = marker
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(Error::InvalidSessionRecord)?;
        Ok(SessionHandle {
            account,
            generation: storage_key("session-generation-v2", [name]),
        })
    }

    // Keep an OS write failure separate from journal and readback errors.
    fn stage(&self, index: &mut Index, session: &SavedSession) -> Result<Result<SessionHandle>> {
        let handle = self.new_handle(account_key(session))?;
        index.staged = Some(handle.clone());
        self.persist(index)?;
        if let Err(error) = self.credentials.write(&handle, session) {
            return Ok(Err(error));
        }
        // A successful write must be readable before the index publishes it
        // or the migration consumes the sole V1 credential.
        let saved = SecretSession(
            self.load_credential(&handle)?
                .ok_or(Error::CredentialStoreAccessFailed)?,
        );
        if saved.0.token != session.token || saved.0.login_session != session.login_session {
            return Err(Error::InvalidSessionRecord);
        }
        Ok(Ok(handle))
    }

    fn load_credential(&self, handle: &SessionHandle) -> Result<Option<SavedSession>> {
        let saved = self.credentials.read(handle)?;
        match saved {
            Some(saved) if !handle.matches(&saved) => {
                let _secret = Zeroizing::new(saved.token);
                Err(Error::InvalidSessionRecord)
            }
            saved => Ok(saved),
        }
    }

    fn retire_stage(index: &mut Index) {
        index.retired.extend(index.staged.take());
    }

    fn cleanup(&self, index: &mut Index, matches: impl Fn(&SessionHandle) -> bool) -> Result<()> {
        if index.retired.is_empty() {
            return Ok(());
        }
        let before = index.retired.len();
        let mut failure = None;
        index.retired.retain(|handle| {
            if !matches(handle) {
                return true;
            }
            match self.credentials.delete(handle) {
                Ok(()) => false,
                Err(error) => {
                    failure = Some(error);
                    true
                }
            }
        });
        if index.retired.len() != before {
            self.persist(index)?;
        }
        failure.map_or(Ok(()), Err)
    }

    fn publish_import(&self, index: &mut Index, handle: SessionHandle) -> Result<()> {
        // A temporary sign-out recorded before migration also applies when
        // another process resumes the migration or recovers a staged import.
        let select = !index
            .removed
            .iter()
            .any(|receipt| receipt.session_only && receipt.sign_out);
        index.staged = None;
        index.migrated = true;
        if select {
            index.select(Some(handle.clone()))?;
        }
        index.profiles.push(handle);
        self.persist(index)?;
        if select {
            let _ = self.cleanup(index, |_| true);
        }
        Ok(())
    }
}

fn account_key(session: &SavedSession) -> String {
    storage_key("session-account-v2", [&*session.server, &*session.user_id])
}

#[derive(Default, Deserialize, Serialize)]
struct Index {
    migrated: bool,
    profiles: Vec<SessionHandle>,
    active: Option<SessionHandle>,
    #[serde(default)]
    active_revision: u64,
    #[serde(default)]
    selection_clear: Option<SelectionClear>,
    staged: Option<SessionHandle>,
    retired: Vec<SessionHandle>,
    #[serde(default)]
    removed: Vec<RemovalReceipt>,
    #[serde(default)]
    session_only: Vec<SessionHandle>,
    #[serde(default)]
    legacy_cleanup: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct SelectionClear {
    binding: SessionHandle,
    previous: SessionHandle,
}

#[derive(Deserialize, Serialize)]
struct RemovalReceipt {
    handle: SessionHandle,
    sign_out: bool,
    #[serde(default)]
    session_only: bool,
    erasure: Option<DraftErasure>,
}

impl Index {
    fn explicit_sign_outs(&self, account: &str) -> HashSet<SessionHandle> {
        self.removed
            .iter()
            .filter(|receipt| receipt.sign_out && receipt.handle.account == account)
            .map(|receipt| receipt.handle.clone())
            .collect()
    }

    fn select(&mut self, active: Option<SessionHandle>) -> Result<()> {
        self.active_revision = self
            .active_revision
            .checked_add(1)
            .ok_or(Error::InvalidSessionRecord)?;
        self.active = active;
        self.selection_clear = None;
        Ok(())
    }

    fn suppresses_legacy(&self, account: &str) -> bool {
        self.removed.iter().any(|receipt| {
            receipt.session_only && receipt.sign_out && receipt.handle.account == account
        })
    }

    fn can_promote_legacy(
        &self,
        account: &str,
        promote: Option<&SessionOnlyHandle>,
    ) -> Result<bool> {
        if let Some(current) = self
            .session_only
            .iter()
            .find(|handle| handle.account == account)
        {
            if promote.is_some_and(|binding| &binding.0 == current) {
                return Ok(true);
            }
            return Err(Error::SessionScopeConflict { remembered: None });
        }
        Ok(false)
    }

    fn valid(&self) -> bool {
        if let Some(receipt) = &self.selection_clear
            && (self.active.is_some()
                || self.active_revision == 0
                || !receipt.binding.valid()
                || !receipt.previous.valid())
        {
            return false;
        }
        let mut accounts = HashSet::new();
        let mut handles = HashSet::new();
        let mut receipts = HashSet::new();
        (self.migrated
            || (self.profiles.is_empty()
                && self.legacy_cleanup.is_none()
                && self.removed.iter().all(|receipt| receipt.session_only)))
            && self.removed.iter().all(|receipt| {
                receipt.handle.valid()
                    && receipts.insert(&receipt.handle)
                    && !self.profiles.contains(&receipt.handle)
                    && !self.session_only.contains(&receipt.handle)
                    && self.staged.as_ref() != Some(&receipt.handle)
                    && receipt
                        .erasure
                        .as_ref()
                        .is_none_or(|erasure| receipt.sign_out && erasure.valid())
            })
            && self
                .profiles
                .iter()
                .chain(&self.session_only)
                .all(|handle| accounts.insert(&handle.account))
            && self
                .active
                .as_ref()
                .is_none_or(|handle| self.profiles.contains(handle))
            && self
                .profiles
                .iter()
                .chain(&self.session_only)
                .chain(&self.staged)
                .chain(&self.retired)
                .all(|handle| handle.valid() && handles.insert(handle))
    }
}

struct SecretSession(SavedSession);

impl Drop for SecretSession {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.0.token.zeroize();
    }
}

trait Credentials: Send + Sync {
    fn legacy(&self) -> Result<Option<SavedSession>>;
    fn consume_legacy(&self, expected: &SavedSession) -> Result<bool>;
    fn read(&self, handle: &SessionHandle) -> Result<Option<SavedSession>>;
    fn write(&self, handle: &SessionHandle, session: &SavedSession) -> Result<()>;
    fn delete(&self, handle: &SessionHandle) -> Result<()>;
}

#[cfg(not(feature = "native-pilot"))]
struct NativeCredentials;

#[cfg(not(feature = "native-pilot"))]
impl Credentials for NativeCredentials {
    fn legacy(&self) -> Result<Option<SavedSession>> {
        super::load_session()
    }

    fn consume_legacy(&self, _expected: &SavedSession) -> Result<bool> {
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        return super::native::consume_legacy(_expected);
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        Err(Error::CredentialStoreUnavailable)
    }

    fn read(&self, _handle: &SessionHandle) -> Result<Option<SavedSession>> {
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        return super::native::read_v2(&_handle.credential_key());
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        Err(Error::CredentialStoreUnavailable)
    }

    fn write(&self, _handle: &SessionHandle, _session: &SavedSession) -> Result<()> {
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        return super::native::write_v2(&_handle.credential_key(), _session);
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        Err(Error::CredentialStoreUnavailable)
    }

    fn delete(&self, _handle: &SessionHandle) -> Result<()> {
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        return super::native::delete_v2(&_handle.credential_key());
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        Err(Error::CredentialStoreUnavailable)
    }
}

#[cfg(feature = "native-pilot")]
struct PilotCredentials;

// Reopening the catalog within this process shares its synthetic credentials.
// A new process starts with an empty map and a new private data directory.
#[cfg(feature = "native-pilot")]
static PILOT_SESSIONS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, SecretSession>>,
> = std::sync::LazyLock::new(Default::default);

#[cfg(feature = "native-pilot")]
impl Credentials for PilotCredentials {
    fn legacy(&self) -> Result<Option<SavedSession>> {
        Ok(None)
    }

    fn consume_legacy(&self, _: &SavedSession) -> Result<bool> {
        Ok(true)
    }

    fn read(&self, handle: &SessionHandle) -> Result<Option<SavedSession>> {
        Ok(PILOT_SESSIONS
            .lock()
            .unwrap()
            .get(&handle.credential_key())
            .map(|session| copy_pilot_session(&session.0)))
    }

    fn write(&self, handle: &SessionHandle, session: &SavedSession) -> Result<()> {
        PILOT_SESSIONS.lock().unwrap().insert(
            handle.credential_key(),
            SecretSession(copy_pilot_session(session)),
        );
        Ok(())
    }

    fn delete(&self, handle: &SessionHandle) -> Result<()> {
        PILOT_SESSIONS
            .lock()
            .unwrap()
            .remove(&handle.credential_key());
        Ok(())
    }
}

#[cfg(feature = "native-pilot")]
fn copy_pilot_session(session: &SavedSession) -> SavedSession {
    SavedSession {
        server: session.server.clone(),
        user_id: session.user_id.clone(),
        token: session.token.clone(),
        login_session: session.login_session,
    }
}

#[cfg(test)]
mod tests;
