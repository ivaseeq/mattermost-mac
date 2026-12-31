//! Registry for controller ownership and routing in one application process.
//! The dispatcher serializes registry calls. Lifecycle and catalog I/O belong
//! to the caller, including joining a retiring controller and its writer.

use std::{
    collections::{HashMap, hash_map::Entry},
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

fn next_id() -> u64 {
    NEXT_ID
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .expect("account runtime identifiers exhausted")
}

/// Use the authenticated client's canonical server and user ID.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct AccountKey {
    server: String,
    user: String,
}

impl AccountKey {
    pub(crate) fn new(server: impl Into<String>, user: impl Into<String>) -> Self {
        Self {
            server: server.into(),
            user: user.into(),
        }
    }
}

/// Stable for one controller, across foreground visits.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct WorkerId {
    account: AccountKey,
    serial: u64,
}

/// Identifies a single requested foreground visit, even when reusing a worker.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Activation {
    worker: WorkerId,
    serial: u64,
}

impl Activation {
    pub(crate) fn worker_id(&self) -> &WorkerId {
        &self.worker
    }
}

enum State<W> {
    Starting,
    Ready(W),
    Retiring(Option<W>),
}

struct Worker<G, W> {
    id: WorkerId,
    generation: G,
    state: State<W>,
}

/// G is the exact credential binding identity, without the secret.
/// W is the dispatcher handle for the installed controller.
pub(crate) struct AccountRuntime<G, W> {
    workers: HashMap<AccountKey, Worker<G, W>>,
    pending: Option<Activation>,
    active: Option<Activation>,
}

impl<G, W> Default for AccountRuntime<G, W> {
    fn default() -> Self {
        Self {
            workers: HashMap::new(),
            pending: None,
            active: None,
        }
    }
}

impl<G: Eq, W> AccountRuntime<G, W> {
    /// Reserve before starting a controller or its writer. An existing
    /// reservation, live instance, or retirement excludes every generation.
    pub(crate) fn reserve(
        &mut self,
        account: AccountKey,
        generation: G,
    ) -> Result<WorkerId, WorkerId> {
        match self.workers.entry(account) {
            Entry::Occupied(entry) => Err(entry.get().id.clone()),
            Entry::Vacant(entry) => {
                let id = WorkerId {
                    account: entry.key().clone(),
                    serial: next_id(),
                };
                entry.insert(Worker {
                    id: id.clone(),
                    generation,
                    state: State::Starting,
                });
                Ok(id)
            }
        }
    }

    /// Reuse a ready instance only for the exact credential generation.
    pub(crate) fn ready_for(&self, account: &AccountKey, generation: &G) -> Option<&WorkerId> {
        let worker = self.workers.get(account)?;
        (&worker.generation == generation && matches!(worker.state, State::Ready(_)))
            .then_some(&worker.id)
    }

    /// Register the completed startup. If retirement won the race, the caller
    /// gets its handle back and must finish stopping it before releasing the slot.
    pub(crate) fn install(&mut self, id: &WorkerId, handle: W) -> Result<(), W> {
        let Some(worker) = self.worker_mut(id) else {
            return Err(handle);
        };
        if !matches!(worker.state, State::Starting) {
            return Err(handle);
        }
        worker.state = State::Ready(handle);
        Ok(())
    }

    /// Route an already accepted result to its owner, including during drain.
    /// Use the captured ID from dispatch, never the active account.
    pub(crate) fn worker(&self, id: &WorkerId) -> Option<&W> {
        match &self.entry(id)?.state {
            State::Ready(handle) | State::Retiring(Some(handle)) => Some(handle),
            State::Starting | State::Retiring(None) => None,
        }
    }

    /// Begin a new switch intent. Supersedes any earlier pending visit.
    /// The current visit remains active until commit.
    pub(crate) fn prepare_activation(&mut self, id: &WorkerId) -> Option<Activation> {
        if matches!(self.entry(id)?.state, State::Retiring(_)) {
            return None;
        }
        let activation = Activation {
            worker: id.clone(),
            serial: next_id(),
        };
        self.pending = Some(activation.clone());
        Some(activation)
    }

    pub(crate) fn activation_is_pending(&self, activation: &Activation) -> bool {
        self.pending.as_ref() == Some(activation)
    }

    /// Confirm the latest ready intent and publish it as one dispatcher step.
    /// Run off the UI thread. The closure must perform the conditional catalog
    /// write synchronously here, after network verification has finished.
    /// A failed or rejected confirmation consumes the ticket and keeps the
    /// previous visit active. An uncertain write must be reconciled separately.
    pub(crate) fn commit_activation<T, E>(
        &mut self,
        activation: &Activation,
        confirm: impl FnOnce() -> Result<Option<T>, E>,
    ) -> Result<Option<T>, E> {
        if !self.activation_is_pending(activation)
            || !self
                .entry(activation.worker_id())
                .is_some_and(|worker| matches!(worker.state, State::Ready(_)))
        {
            return Ok(None);
        }
        let pending = self.pending.take();
        let confirmed = confirm()?;
        if confirmed.is_some() {
            self.active = pending;
        }
        Ok(confirmed)
    }

    pub(crate) fn cancel_activation(&mut self, activation: &Activation) -> bool {
        if !self.activation_is_pending(activation) {
            return false;
        }
        self.pending = None;
        true
    }

    /// Stamp a publication from this worker before queuing it for the UI.
    pub(crate) fn activation_for(&self, id: &WorkerId) -> Option<&Activation> {
        self.active.as_ref().filter(|visit| visit.worker_id() == id)
    }

    /// Gate foreground commands and rendering with the visit captured at
    /// enqueue time. Recheck inside the event-loop callback before rendering.
    pub(crate) fn foreground(&self, activation: &Activation) -> Option<&W> {
        if self.active.as_ref() != Some(activation) {
            return None;
        }
        let State::Ready(handle) = &self.entry(activation.worker_id())?.state else {
            return None;
        };
        Some(handle)
    }

    /// Stop new work for this instance immediately. Keep its ownership through
    /// drain and prevent its queued UI work from reaching a later visit.
    pub(crate) fn begin_retire(&mut self, id: &WorkerId) -> bool {
        let Some(worker) = self.worker_mut(id) else {
            return false;
        };
        let handle = match std::mem::replace(&mut worker.state, State::Retiring(None)) {
            State::Starting => None,
            State::Ready(handle) => Some(handle),
            State::Retiring(handle) => {
                worker.state = State::Retiring(handle);
                return false;
            }
        };
        worker.state = State::Retiring(handle);
        if self
            .active
            .as_ref()
            .is_some_and(|visit| visit.worker_id() == id)
        {
            self.active = None;
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|visit| visit.worker_id() == id)
        {
            self.pending = None;
        }
        true
    }

    /// Acknowledge only after startup has settled and the controller and writer
    /// have stopped, including failed starts with no writer. A timeout or a
    /// detached writer does not release this slot.
    pub(crate) fn confirm_stopped(&mut self, id: &WorkerId) -> bool {
        if !self
            .entry(id)
            .is_some_and(|worker| matches!(worker.state, State::Retiring(_)))
        {
            return false;
        }
        self.workers.remove(&id.account);
        true
    }

    fn entry(&self, id: &WorkerId) -> Option<&Worker<G, W>> {
        self.workers
            .get(&id.account)
            .filter(|worker| &worker.id == id)
    }

    fn worker_mut(&mut self, id: &WorkerId) -> Option<&mut Worker<G, W>> {
        self.workers
            .get_mut(&id.account)
            .filter(|worker| &worker.id == id)
    }
}

#[cfg(test)]
#[path = "account_runtime/tests.rs"]
mod tests;
