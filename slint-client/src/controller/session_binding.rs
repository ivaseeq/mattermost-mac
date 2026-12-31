//! Local session binding for one authenticated worker. Run catalogue operations
//! off the UI thread, after checking the worker's authentication epoch.

#[allow(
    dead_code,
    reason = "The account switch dispatcher is wired separately"
)]
pub(super) mod switch;

use local_state::{
    Error, LocalState, Result, SavedSession, SessionCatalog, SessionHandle, SessionIndex,
    SessionOnlyHandle, SessionRemoval,
};

pub(super) struct Sessions<C = SessionCatalog>(C);

impl Sessions {
    pub(super) fn open() -> Result<Self> {
        SessionCatalog::open().map(Self)
    }
}

/// Captured before network authentication. Use all four fields with
/// Client::resume_saved. Keep the handle for a 401 and never try another saved
/// profile if this attempt fails.
pub(super) struct Resume {
    handle: SessionHandle,
    saved: SavedSession,
}

impl Resume {
    pub(super) fn saved(&self) -> &SavedSession {
        &self.saved
    }

    pub(super) fn into_handle(self) -> SessionHandle {
        self.handle
    }
}

#[derive(Clone)]
enum Generation<T> {
    Remembered(SessionHandle),
    SessionOnly {
        handle: T,
        previous: Option<SessionHandle>,
        previous_revision: u64,
    },
}

/// Local storage scope for an already verified account. Hold the exact
/// binding alongside the worker, including when opening a second writer.
#[derive(Clone)]
pub(super) struct Binding<T = SessionOnlyHandle> {
    server: String,
    user: String,
    generation: Generation<T>,
}

impl<T> Binding<T> {
    pub(super) fn remembered_handle(&self) -> Option<&SessionHandle> {
        match &self.generation {
            Generation::Remembered(handle) => Some(handle),
            Generation::SessionOnly { .. } => None,
        }
    }

    pub(super) fn matches_identity(&self, server: &str, user: &str) -> bool {
        self.server == server && self.user == user
    }

    fn new(session: &SavedSession, generation: Generation<T>) -> Self {
        Self {
            server: session.server.clone(),
            user: session.user_id.clone(),
            generation,
        }
    }
}

pub(super) enum Remember<T = SessionOnlyHandle> {
    Remembered(Binding<T>),
    SessionOnly(Binding<T>),
    /// Recover by calling resolve on this exact binding. Preserve it until
    /// resolved and use it for any explicit sign-out during reconciliation.
    Uncertain(Binding<T>),
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum Activation {
    Selected,
    Stale,
    /// This binding cannot be stored as the active resume selection.
    SessionOnly,
}

impl<C: Catalog> Sessions<C> {
    #[cfg(test)]
    pub(super) fn with_catalog(catalog: C) -> Self {
        Self(catalog)
    }

    pub(super) fn prepare_resume(&self) -> Result<Option<Resume>> {
        self.0.migrate_legacy()?;
        let Some(handle) = self.0.index()?.active else {
            return Ok(None);
        };
        let Some(saved) = self.0.load(&handle)? else {
            return Ok(None);
        };
        if !self.is_active(&handle)? {
            return Ok(None);
        }
        Ok(Some(Resume { handle, saved }))
    }

    /// Call after Client::resume_saved and the controller's epoch check. This
    /// can reject an activation that changed during network authentication.
    pub(super) fn finish_resume(
        &self,
        resume: Resume,
        verified_server: &str,
        verified_user: &str,
    ) -> Result<Option<Binding<C::Temporary>>> {
        if resume.saved.server != verified_server || resume.saved.user_id != verified_user {
            return Err(Error::InvalidSessionRecord);
        }
        if !self.is_active(&resume.handle)? {
            return Ok(None);
        }
        Ok(Some(Binding::new(
            &resume.saved,
            Generation::Remembered(resume.handle),
        )))
    }

    fn is_active(&self, handle: &SessionHandle) -> Result<bool> {
        Ok(self.0.index()?.active.as_ref() == Some(handle))
    }

    /// Use only credentials from the authenticated client's verified server,
    /// /users/me ID and login provenance. Pass a replacement only after
    /// explicit consent to retire that exact saved login for local-only use.
    /// Selection is a separate step after the worker accepts this result.
    pub(super) fn remember_verified(
        &self,
        verified: &SavedSession,
        replace_for_temporary: Option<&SessionHandle>,
    ) -> Result<Remember<C::Temporary>> {
        let previous = self.0.index()?;
        if replace_for_temporary.is_none() {
            match self.0.remember_manual_login(verified) {
                Ok(Some(handle)) => {
                    return Ok(Remember::Remembered(Binding::new(
                        verified,
                        Generation::Remembered(handle),
                    )));
                }
                Err(Error::SessionCommitUncertain { handle }) => {
                    return Ok(Remember::Uncertain(Binding::new(
                        verified,
                        Generation::Remembered(handle),
                    )));
                }
                Ok(None) | Err(Error::CredentialStoreUnavailable) => {}
                Err(error) => return Err(error),
            }
        }
        // An explicitly confirmed replacement is a local-only operation. The
        // catalogue compares the supplied generation before changing anything.
        let (expected, revision) = match replace_for_temporary {
            Some(replaced) if previous.active.as_ref() == Some(replaced) => {
                // Retiring this account also removes its own resume selection.
                (
                    None,
                    previous
                        .active_revision
                        .checked_add(1)
                        .ok_or(Error::InvalidSessionRecord)?,
                )
            }
            _ => (previous.active, previous.active_revision),
        };
        let handle = self.0.begin_session_only(
            &verified.server,
            &verified.user_id,
            replace_for_temporary,
        )?;
        Ok(Remember::SessionOnly(Binding::new(
            verified,
            Generation::SessionOnly {
                handle,
                previous: expected,
                previous_revision: revision,
            },
        )))
    }

    /// Reconcile an uncertain publication using the index, avoiding another
    /// credential read. An error leaves the binding unresolved.
    pub(super) fn resolve(&self, candidate: &Binding<C::Temporary>) -> Result<bool> {
        let Generation::Remembered(handle) = &candidate.generation else {
            return Ok(false);
        };
        Ok(self.0.index()?.profiles.contains(handle))
    }

    /// Explicit selection after the controller accepts the authentication
    /// result. Only activate a remembered or resolved binding. For a local-only
    /// binding, retire the former selection only if the observation still holds.
    /// On an I/O error retry with this same binding and snapshot. A newer
    /// selection makes the retry stale.
    pub(super) fn activate(&self, binding: &Binding<C::Temporary>) -> Result<Activation> {
        match &binding.generation {
            Generation::Remembered(handle) => self.0.set_active(handle).map(|selected| {
                if selected {
                    Activation::Selected
                } else {
                    Activation::Stale
                }
            }),
            Generation::SessionOnly {
                handle,
                previous,
                previous_revision,
            } => self
                .0
                .clear_active_if(handle, previous.as_ref(), *previous_revision)
                .map(|cleared| {
                    if cleared {
                        Activation::SessionOnly
                    } else {
                        Activation::Stale
                    }
                }),
        }
    }

    /// Reconcile a failed selection without selecting a remembered account again.
    pub(super) fn reconcile_activation(
        &self,
        binding: &Binding<C::Temporary>,
    ) -> Result<Activation> {
        match &binding.generation {
            Generation::Remembered(handle) => self.is_active(handle).map(|active| {
                if active {
                    Activation::Selected
                } else {
                    Activation::Stale
                }
            }),
            Generation::SessionOnly { .. } => self.activate(binding),
        }
    }

    pub(super) fn index(&self) -> Result<local_state::SessionIndex> {
        self.0.index()
    }

    pub(super) fn remembered_selection_is_current(
        &self,
        binding: &Binding<C::Temporary>,
    ) -> Result<bool> {
        match &binding.generation {
            Generation::Remembered(handle) => self.is_active(handle),
            Generation::SessionOnly { .. } => Ok(true),
        }
    }

    /// Open or reopen the worker's store. A stale binding returns None.
    /// Never fall back to a raw LocalState opener for either outcome.
    pub(super) fn open_local_state(
        &self,
        binding: &Binding<C::Temporary>,
    ) -> Result<Option<C::Store>> {
        match &binding.generation {
            Generation::Remembered(handle) => {
                self.0
                    .open_local_state(handle, &binding.server, &binding.user)
            }
            Generation::SessionOnly { handle, .. } => {
                self.0
                    .open_session_only_local_state(handle, &binding.server, &binding.user)
            }
        }
    }

    /// For an exact resume attempt rejected with 401, including before a
    /// worker binding was created. Retire only that saved generation.
    pub(super) fn expire_saved(&self, handle: &SessionHandle) -> Result<SessionRemoval> {
        self.0.forget(handle)
    }

    /// Drop the expired local-only worker and its writer on None. Its local
    /// work remains available to a later verified authentication.
    pub(super) fn expire(&self, binding: &Binding<C::Temporary>) -> Result<Option<SessionRemoval>> {
        match &binding.generation {
            Generation::Remembered(handle) => self.0.forget(handle).map(Some),
            Generation::SessionOnly { .. } => Ok(None),
        }
    }

    /// Preserve CleanupPending and Stale for the caller. Server logout belongs
    /// to the authenticated client and retains its original login provenance.
    pub(super) fn sign_out(&self, binding: &Binding<C::Temporary>) -> Result<SessionRemoval> {
        match &binding.generation {
            Generation::Remembered(handle) => {
                self.0.sign_out(handle, &binding.server, &binding.user)
            }
            Generation::SessionOnly { handle, .. } => {
                self.0
                    .sign_out_session_only(handle, &binding.server, &binding.user)
            }
        }
    }
}

// This seam covers the existing catalogue API, so Fake tests also compile the
// production delegation without accessing a native credential store.
pub(super) trait Catalog {
    type Temporary;
    type Store;

    fn migrate_legacy(&self) -> Result<()>;
    fn index(&self) -> Result<SessionIndex>;
    fn load(&self, handle: &SessionHandle) -> Result<Option<SavedSession>>;
    fn remember_manual_login(&self, session: &SavedSession) -> Result<Option<SessionHandle>>;
    fn begin_session_only(
        &self,
        server: &str,
        user: &str,
        replace: Option<&SessionHandle>,
    ) -> Result<Self::Temporary>;
    fn set_active(&self, handle: &SessionHandle) -> Result<bool>;
    fn clear_active_if(
        &self,
        binding: &Self::Temporary,
        expected: Option<&SessionHandle>,
        revision: u64,
    ) -> Result<bool>;
    fn open_local_state(
        &self,
        handle: &SessionHandle,
        server: &str,
        user: &str,
    ) -> Result<Option<Self::Store>>;
    fn open_session_only_local_state(
        &self,
        handle: &Self::Temporary,
        server: &str,
        user: &str,
    ) -> Result<Option<Self::Store>>;
    fn forget(&self, handle: &SessionHandle) -> Result<SessionRemoval>;
    fn sign_out(&self, handle: &SessionHandle, server: &str, user: &str) -> Result<SessionRemoval>;
    fn sign_out_session_only(
        &self,
        handle: &Self::Temporary,
        server: &str,
        user: &str,
    ) -> Result<SessionRemoval>;
}

impl Catalog for SessionCatalog {
    type Temporary = SessionOnlyHandle;
    type Store = LocalState;

    fn migrate_legacy(&self) -> Result<()> {
        self.migrate_legacy()
    }
    fn index(&self) -> Result<SessionIndex> {
        self.index()
    }
    fn load(&self, handle: &SessionHandle) -> Result<Option<SavedSession>> {
        self.load(handle)
    }
    fn remember_manual_login(&self, session: &SavedSession) -> Result<Option<SessionHandle>> {
        self.remember_manual_login(session)
    }
    fn begin_session_only(
        &self,
        server: &str,
        user: &str,
        replace: Option<&SessionHandle>,
    ) -> Result<Self::Temporary> {
        self.begin_session_only(server, user, replace)
    }
    fn set_active(&self, handle: &SessionHandle) -> Result<bool> {
        self.set_active(handle)
    }
    fn clear_active_if(
        &self,
        binding: &Self::Temporary,
        expected: Option<&SessionHandle>,
        revision: u64,
    ) -> Result<bool> {
        self.clear_active_if(binding, expected, revision)
    }
    fn open_local_state(
        &self,
        handle: &SessionHandle,
        server: &str,
        user: &str,
    ) -> Result<Option<Self::Store>> {
        self.open_local_state(handle, server, user)
    }
    fn open_session_only_local_state(
        &self,
        handle: &Self::Temporary,
        server: &str,
        user: &str,
    ) -> Result<Option<Self::Store>> {
        self.open_session_only_local_state(handle, server, user)
    }
    fn forget(&self, handle: &SessionHandle) -> Result<SessionRemoval> {
        self.forget(handle)
    }
    fn sign_out(&self, handle: &SessionHandle, server: &str, user: &str) -> Result<SessionRemoval> {
        self.sign_out(handle, server, user)
    }
    fn sign_out_session_only(
        &self,
        handle: &Self::Temporary,
        server: &str,
        user: &str,
    ) -> Result<SessionRemoval> {
        self.sign_out_session_only(handle, server, user)
    }
}

#[cfg(test)]
mod tests;
