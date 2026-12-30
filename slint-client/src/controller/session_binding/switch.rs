use super::{
    Binding, Catalog, Error, Generation, Result, SavedSession, SessionCatalog, SessionHandle,
    SessionIndex, Sessions,
};

pub(in crate::controller) trait SwitchCatalog: Catalog {
    fn set_active_if(
        &self,
        target: &SessionHandle,
        expected: Option<&SessionHandle>,
        revision: u64,
    ) -> Result<bool>;
}

impl SwitchCatalog for SessionCatalog {
    fn set_active_if(
        &self,
        target: &SessionHandle,
        expected: Option<&SessionHandle>,
        revision: u64,
    ) -> Result<bool> {
        self.set_active_if(target, expected, revision)
    }
}

/// One explicit selection, captured before network authentication.
pub(in crate::controller) struct PreparedSwitch {
    selection: SwitchSelection,
    saved: SavedSession,
}

/// The conditional write, kept separately from the verified worker binding.
pub(in crate::controller) struct SwitchSelection {
    target: SessionHandle,
    previous: Option<SessionHandle>,
    revision: u64,
}

impl SwitchSelection {
    pub(in crate::controller) fn handle(&self) -> &SessionHandle {
        &self.target
    }

    fn matches(&self, index: &SessionIndex) -> bool {
        index.active == self.previous
            && index.active_revision == self.revision
            && index.profiles.contains(&self.target)
    }
}

impl PreparedSwitch {
    /// Pass all fields to Client::resume_saved.
    pub(in crate::controller) fn saved(&self) -> &SavedSession {
        &self.saved
    }

    /// Retire this exact target if the verification request returns 401.
    pub(in crate::controller) fn into_handle(self) -> SessionHandle {
        self.selection.target
    }
}

impl<C: SwitchCatalog> Sessions<C> {
    /// Use the active handle and revision observed when the user chose target.
    /// This does not open workspace storage or change the resume selection.
    pub(in crate::controller) fn prepare_switch(
        &self,
        target: &SessionHandle,
        expected: Option<&SessionHandle>,
        revision: u64,
    ) -> Result<Option<PreparedSwitch>> {
        let selection = SwitchSelection {
            target: target.clone(),
            previous: expected.cloned(),
            revision,
        };
        if !selection.matches(&self.0.index()?) {
            return Ok(None);
        }
        let Some(saved) = self.0.load(target)? else {
            return Ok(None);
        };
        Ok(Some(PreparedSwitch { selection, saved }))
    }

    /// Validate the worker binding without publishing the active selection.
    pub(in crate::controller) fn verify_switch(
        &self,
        prepared: PreparedSwitch,
        verified_server: &str,
        verified_user: &str,
    ) -> Result<Option<(Binding<C::Temporary>, SwitchSelection)>> {
        if prepared.saved.server != verified_server || prepared.saved.user_id != verified_user {
            return Err(Error::InvalidSessionRecord);
        }
        if !prepared.selection.matches(&self.0.index()?) {
            return Ok(None);
        }
        let binding = Binding::new(
            &prepared.saved,
            Generation::Remembered(prepared.selection.target.clone()),
        );
        Ok(Some((binding, prepared.selection)))
    }

    /// The registry calls this synchronously when committing a ready activation.
    pub(in crate::controller) fn commit_switch(
        &self,
        selection: SwitchSelection,
    ) -> Result<Option<()>> {
        Ok(self
            .0
            .set_active_if(
                &selection.target,
                selection.previous.as_ref(),
                selection.revision,
            )?
            .then_some(()))
    }
}
