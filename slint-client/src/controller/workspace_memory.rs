use local_state::{Error, LocalState, Result, WorkspaceView, WorkspaceViewRevision};
use std::time::Duration;
use tokio::time::Instant;

const QUIET_PERIOD: Duration = Duration::from_millis(250);
const MAX_DELAY: Duration = Duration::from_secs(2);

/// The account actor supplies the verified storage handle for the life of this queue.
/// Load before checking access, then observe confirmed routes and positions.
/// A revoke or CAS conflict retires the observation stream. Reload before
/// a new access check and discard samples from the retired UI route.
pub(super) struct WorkspaceMemory {
    store: LocalState,
    saved: Option<WorkspaceView>,
    revision: WorkspaceViewRevision,
    pending: Option<Pending>,
    observing: bool,
}

struct Pending {
    view: WorkspaceView,
    due: Instant,
    latest: Instant,
}

impl WorkspaceMemory {
    pub(super) fn load(store: LocalState) -> Result<Self> {
        let (saved, revision) = store.workspace_view_state_recovering()?;
        Ok(Self {
            store,
            saved,
            revision,
            pending: None,
            observing: true,
        })
    }

    /// Start a new confirmation against this same account generation.
    pub(super) fn reload(&mut self) -> Result<()> {
        self.observing = false;
        self.pending = None;
        self.saved = None;
        (self.saved, self.revision) = self.store.workspace_view_state_recovering()?;
        self.observing = true;
        Ok(())
    }

    /// A disk hint. The caller still has to recheck access before restoring it.
    pub(super) fn saved(&self) -> Option<&WorkspaceView> {
        self.saved.as_ref()
    }

    pub(super) fn observe(&mut self, view: WorkspaceView, now: Instant) {
        if !self.observing
            || self
                .pending
                .as_ref()
                .is_some_and(|pending| pending.view == view)
        {
            return;
        }
        if self.saved.as_ref() == Some(&view) {
            self.pending = None;
            return;
        }
        let latest = self
            .pending
            .as_ref()
            .map_or_else(|| now + MAX_DELAY, |pending| pending.latest);
        self.pending = Some(Pending {
            view,
            due: (now + QUIET_PERIOD).min(latest),
            latest,
        });
    }

    /// The worker can use one timer for this deadline. After a storage error,
    /// pace any retry at the caller instead of immediately firing it again.
    pub(super) fn next_flush_at(&self) -> Option<Instant> {
        self.pending.as_ref().map(|pending| pending.due)
    }

    pub(super) fn flush_due(&mut self, now: Instant) -> Result<bool> {
        if self.next_flush_at().is_some_and(|due| now >= due) {
            self.flush()
        } else {
            Ok(true)
        }
    }

    /// On a storage error the pending view retains its original revision.
    /// A CAS conflict drops it and disarms the observation stream.
    pub(super) fn flush(&mut self) -> Result<bool> {
        let Some(pending) = self.pending.as_ref() else {
            return Ok(true);
        };
        let revision = match self.store.set_workspace_view(&self.revision, &pending.view) {
            Ok(Some(revision)) => revision,
            Ok(None) => return self.refresh_after_conflict(),
            Err(Error::InvalidLocalRecord) => return self.recover_invalid_record(),
            Err(error) => return Err(error),
        };
        self.revision = revision;
        self.saved = self.pending.take().map(|pending| pending.view);
        Ok(true)
    }

    /// Fence the retired observation stream and clear the supplied scope.
    /// A pending view outside this scope may keep its original authorization
    /// after our own successful clear. On conflict it is discarded, and the
    /// caller decides whether the revocation still applies to the new state.
    pub(super) fn revoke(
        &mut self,
        team: &str,
        room: Option<&str>,
        thread: Option<&str>,
    ) -> Result<bool> {
        self.observing = false;
        if self.pending.as_ref().is_some_and(|pending| {
            let view = &pending.view;
            view.team == team
                && room.is_none_or(|room| view.room == room)
                && thread.is_none_or(|thread| view.thread.as_deref() == Some(thread))
        }) {
            self.pending = None;
        }

        let (cleared, revision) =
            match self
                .store
                .clear_workspace_view(&self.revision, team, room, thread)
            {
                Ok(Some(result)) => result,
                Ok(None) => return self.refresh_after_conflict(),
                Err(Error::InvalidLocalRecord) => return self.recover_invalid_record(),
                Err(error) => return Err(error),
            };
        if cleared {
            self.saved = None;
        }
        self.revision = revision;
        Ok(true)
    }

    fn refresh_after_conflict(&mut self) -> Result<bool> {
        self.observing = false;
        self.pending = None;
        self.saved = None;
        (self.saved, self.revision) = self.store.workspace_view_state_recovering()?;
        Ok(false)
    }

    fn recover_invalid_record(&mut self) -> Result<bool> {
        let (saved, revision) = self.store.workspace_view_state_recovering()?;
        if revision == self.revision {
            return Err(Error::InvalidLocalRecord);
        }
        self.observing = false;
        self.pending = None;
        (self.saved, self.revision) = (saved, revision);
        Ok(false)
    }
}

#[cfg(test)]
#[path = "workspace_memory/tests.rs"]
mod tests;
