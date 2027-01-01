//! Serialize account handoffs on the runtime. UI callbacks only enqueue work.

use crate::{
    account_runtime::{AccountKey, AccountRuntime, Activation, WorkerId},
    accounts::SwitchRequest,
    controller::{
        Command, Snapshot,
        manual_auth::AttemptId,
        runtime::{
            self, AccountSwitch, DeferredExpiry, DeferredReplacement, ForegroundPorts, HeldWorker,
            OwnerIdentity, PreparedManual, SessionOnlySelection, StartFailure, TransferredOwner,
            VerifiedAccount, Worker, WorkerCommand, WorkerEvent, WorkerExit,
        },
    },
    draft_io::{DraftPublication, ExitMode},
};
use local_state::SessionHandle;
use std::{
    future::Future,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
    },
};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
};

pub(crate) type Selection = SwitchRequest<SessionHandle, Activation>;

/// The verifier runs off the UI thread, verifies the exact credential and
/// returns the worker input plus the still-uncommitted catalog operation.
pub(crate) struct VerifiedSwitch {
    pub(crate) target: SessionHandle,
    pub(crate) account: VerifiedAccount,
    pub(crate) confirm: Box<dyn FnOnce() -> local_state::Result<Option<()>> + Send>,
}

/// Uses the verified worker/conditional selection split from controller::runtime.
pub(crate) async fn verify_remembered(
    target: SessionHandle,
    expected: Option<SessionHandle>,
    revision: u64,
) -> Result<Option<VerifiedSwitch>, String> {
    let Some(prepared) = AccountSwitch::prepare(&target, expected.as_ref(), revision)
        .map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    let client = resume_prepared(&prepared)
        .await
        .map_err(|error| error.to_string())?;
    let Some((account, selection)) = prepared.verify(client).map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    Ok(Some(VerifiedSwitch {
        target: selection.handle().clone(),
        account,
        confirm: Box::new(move || selection.commit()),
    }))
}

async fn resume_prepared(prepared: &AccountSwitch) -> mm_client::Result<mm_client::Client> {
    let saved = prepared.saved();
    mm_client::Client::resume_saved(
        &saved.server,
        &saved.token,
        &saved.user_id,
        saved.login_session,
    )
    .await
}

async fn retry_deferred_reauth(
    replacement: &DeferredReplacement,
    expected: Option<&SessionHandle>,
    revision: u64,
    ticket: &SwitchTicket,
) -> Result<Option<PreparedManual>, String> {
    if expected != Some(&replacement.handle)
        || revision != replacement.revision
        || !ticket.is_pending()
    {
        return Ok(None);
    }
    let Some(prepared) = replacement.prepare().map_err(|error| error.to_string())? else {
        return Ok(None);
    };
    // A second password login can issue a different token. Resume the
    // published credential instead of replacing it or attaching that token.
    let resumed = resume_prepared(&prepared)
        .await
        .map_err(|error| error.to_string())?;
    if !ticket.is_pending() {
        return Ok(None);
    }
    prepared.verify_manual(resumed)
}

#[derive(Clone)]
pub(crate) struct Foreground {
    pub(crate) activation: Activation,
    pub(crate) handle: SessionHandle,
    pub(crate) ports: ForegroundPorts,
}

pub(crate) enum Event {
    Busy(bool),
    Foreground(Option<Foreground>),
    SessionOnly(SessionOnlyVisit),
    Snapshot(Activation, Arc<Snapshot>),
    Failed(String),
}

type WorkerSender = mpsc::UnboundedSender<WorkerCommand<Activation>>;
type Route = Arc<Mutex<RouteState>>;

const NOTIFICATION_CAPACITY: usize = 32;
pub(crate) type NotificationReceiver = mpsc::Receiver<(u64, u64, mm_client::NotificationEvent)>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct ExitScope(u64);

#[cfg(test)]
impl ExitScope {
    pub(crate) fn for_test(revision: u64) -> Self {
        Self(revision)
    }
}

#[derive(Default)]
struct RouteState {
    foreground: Option<(Activation, WorkerSender)>,
    notifications: Option<NotificationReceiver>,
    session_only: bool,
    revision: u64,
}

impl RouteState {
    fn scope(&self, activation: Option<&Activation>) -> Option<ExitScope> {
        (self.foreground.as_ref().map(|(visit, _)| visit) == activation)
            .then_some(ExitScope(self.revision))
    }

    fn replace(&mut self, foreground: Option<(Activation, WorkerSender)>, session_only: bool) {
        self.revision = self
            .revision
            .checked_add(1)
            .expect("account route revisions exhausted");
        self.foreground = foreground;
        self.notifications = None;
        self.session_only = session_only;
    }
}

#[derive(Clone, Default)]
pub(crate) struct SwitchTicket(Arc<AtomicU8>);

impl SwitchTicket {
    const PENDING: u8 = 0;
    const CANCELLED: u8 = 1;
    const COMMITTED: u8 = 2;
    const PREPARING: u8 = 3;

    pub(crate) fn cancel(&self) -> bool {
        self.transition(Self::CANCELLED)
    }

    fn claim(&self) -> bool {
        self.transition(Self::COMMITTED)
    }

    fn is_pending(&self) -> bool {
        matches!(
            self.0.load(Ordering::Acquire),
            Self::PENDING | Self::PREPARING
        )
    }

    fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire) == Self::CANCELLED
    }

    fn begin_preparation(&self) -> bool {
        self.0
            .compare_exchange(
                Self::PENDING,
                Self::PREPARING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    fn transition(&self, state: u8) -> bool {
        self.0
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                matches!(current, Self::PENDING | Self::PREPARING).then_some(state)
            })
            .is_ok()
    }
}

/// Keep this ticket beside the corresponding ManualAuth attempt. Dropping it
/// or explicitly cancelling it prevents an uncommitted activation.
pub(crate) struct ManualIntent {
    attempt: AttemptId,
    scope: ExitScope,
    previous_ticket: Option<SwitchTicket>,
    expected: Option<SessionHandle>,
    revision: u64,
    ticket: SwitchTicket,
    submitted: bool,
}

impl ManualIntent {
    pub(crate) fn cancel(&self) -> bool {
        self.ticket.cancel()
    }
}

impl Drop for ManualIntent {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub(crate) enum ManualSignIn {
    Remembered(Activation),
    /// The dispatcher owns this worker, including its writer. Use this visit's
    /// ports and the same dispatch handle for commands and scoped shutdown.
    SessionOnly(SessionOnlyVisit),
}

#[derive(Clone)]
pub(crate) struct SessionOnlyVisit {
    pub(crate) activation: Activation,
    pub(crate) ports: ForegroundPorts,
}

pub(crate) type ManualResult = Result<Option<ManualSignIn>, String>;

struct ManualSelection {
    scope: ExitScope,
    expected: Option<SessionHandle>,
    revision: u64,
    client: mm_client::Client,
    ticket: SwitchTicket,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StopOutcome {
    Stopped,
    Failed,
    CatalogUnavailable,
}

enum Input {
    Switch(ExitScope, Selection, SwitchTicket),
    Manual(ManualSelection, oneshot::Sender<ManualResult>),
    ReserveOwner(
        OwnerIdentity,
        mpsc::UnboundedSender<Input>,
        oneshot::Sender<Option<OwnerReservation>>,
    ),
    CancelOwner(WorkerId),
    FenceOwner(WorkerId),
    AdoptOwner(
        WorkerId,
        Box<TransferredOwner>,
        Option<std::sync::Arc<local_state::SessionIndex>>,
        oneshot::Sender<Result<Activation, OwnerAdoptionError>>,
    ),
    Accepted(WorkerId, Command),
    CheckDrafts(oneshot::Sender<bool>),
    Stop(Option<ExitScope>, ExitMode, oneshot::Sender<StopOutcome>),
}

pub(crate) struct OwnerReservation {
    identity: OwnerIdentity,
    id: Option<WorkerId>,
    input: mpsc::UnboundedSender<Input>,
    transfer_requested: bool,
}

pub(crate) enum OwnerAdoptionError {
    Unadopted(Box<TransferredOwner>),
    Rejected(String),
    SelectionChanged,
    Unconfirmed,
}

impl OwnerReservation {
    pub(crate) fn mark_transfer_requested(&mut self) {
        self.transfer_requested = true;
    }

    pub(crate) fn release_after_refusal(mut self) {
        self.transfer_requested = false;
    }

    #[cfg(test)]
    pub(crate) async fn adopt(
        self,
        owner: Box<TransferredOwner>,
    ) -> Result<Activation, OwnerAdoptionError> {
        self.adopt_with_selection(owner, None).await
    }

    pub(crate) async fn adopt_with_selection(
        mut self,
        owner: Box<TransferredOwner>,
        startup: Option<std::sync::Arc<local_state::SessionIndex>>,
    ) -> Result<Activation, OwnerAdoptionError> {
        if self.identity != owner.identity {
            return Err(OwnerAdoptionError::Unadopted(owner));
        }
        let id = self
            .id
            .take()
            .expect("an unused reservation owns its worker ID");
        let (reply, result) = oneshot::channel();
        match self
            .input
            .send(Input::AdoptOwner(id, owner, startup, reply))
        {
            Ok(()) => result.await.map_err(|_| OwnerAdoptionError::Unconfirmed)?,
            Err(error) => match error.0 {
                Input::AdoptOwner(_, owner, _, _) => Err(OwnerAdoptionError::Unadopted(owner)),
                _ => unreachable!(),
            },
        }
    }
}

impl Drop for OwnerReservation {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            let request = if self.transfer_requested {
                Input::FenceOwner(id)
            } else {
                Input::CancelOwner(id)
            };
            let _ = self.input.send(request);
        }
    }
}

#[derive(Clone)]
pub(crate) struct Handle {
    input: mpsc::UnboundedSender<Input>,
    latest: Arc<Mutex<Option<SwitchTicket>>>,
    route: Route,
}

impl Handle {
    pub(crate) fn begin_manual(
        &self,
        attempt: AttemptId,
        foreground: Option<&Activation>,
        expected: Option<SessionHandle>,
        revision: u64,
    ) -> Option<ManualIntent> {
        let scope = self.exit_scope(foreground)?;
        self.begin_manual_scoped(scope, attempt, foreground, expected, revision)
    }

    pub(crate) fn begin_manual_scoped(
        &self,
        scope: ExitScope,
        attempt: AttemptId,
        foreground: Option<&Activation>,
        expected: Option<SessionHandle>,
        revision: u64,
    ) -> Option<ManualIntent> {
        let latest = self.latest.lock().unwrap();
        let route = self.route.lock().unwrap();
        if route.session_only || route.scope(foreground) != Some(scope) {
            return None;
        }
        Some(ManualIntent {
            attempt,
            scope,
            previous_ticket: latest.clone(),
            expected,
            revision,
            ticket: SwitchTicket::default(),
            submitted: false,
        })
    }

    /// Submit only the client consumed by ManualAuth::take_verified for this attempt.
    pub(crate) fn submit_manual(
        &self,
        intent: &mut ManualIntent,
        attempt: &AttemptId,
        client: mm_client::Client,
    ) -> Option<oneshot::Receiver<ManualResult>> {
        if intent.submitted || !intent.attempt.matches(attempt) || !intent.ticket.is_pending() {
            return None;
        }
        // Check the visit and switch ticket from Begin before superseding any work.
        let mut latest = self.latest.lock().unwrap();
        let route = self.route.lock().unwrap();
        let same_ticket = match (&*latest, &intent.previous_ticket) {
            (Some(current), Some(previous)) => Arc::ptr_eq(&current.0, &previous.0),
            (None, None) => true,
            _ => false,
        };
        if intent.scope != ExitScope(route.revision) || !same_ticket {
            intent.cancel();
            return None;
        }
        let selection = ManualSelection {
            scope: intent.scope,
            expected: intent.expected.clone(),
            revision: intent.revision,
            client,
            ticket: intent.ticket.clone(),
        };
        let (reply, result) = oneshot::channel();
        if self.input.send(Input::Manual(selection, reply)).is_err() {
            intent.cancel();
            return None;
        }
        intent.submitted = true;
        if let Some(previous) = latest.replace(intent.ticket.clone()) {
            previous.cancel();
        }
        Some(result)
    }
    pub(crate) async fn reserve_owner(&self, identity: OwnerIdentity) -> Option<OwnerReservation> {
        let (reply, result) = oneshot::channel();
        self.input
            .send(Input::ReserveOwner(identity, self.input.clone(), reply))
            .ok()?;
        result.await.ok().flatten()
    }

    /// An initial remembered restore uses the observed active handle/revision
    /// with `foreground: None`, through the same verified path as Switch.
    pub(crate) fn switch(&self, selection: Selection) -> Option<SwitchTicket> {
        let scope = self.exit_scope(selection.foreground.as_ref())?;
        self.switch_scoped(scope, selection)
    }

    /// Use the scope captured when a vacant sign-in screen published its choices.
    pub(crate) fn switch_scoped(
        &self,
        scope: ExitScope,
        selection: Selection,
    ) -> Option<SwitchTicket> {
        let mut latest = self.latest.lock().unwrap();
        let route = self.route.lock().unwrap();
        if route.session_only || route.scope(selection.foreground.as_ref()) != Some(scope) {
            return None;
        }
        let ticket = SwitchTicket::default();
        self.input
            .send(Input::Switch(scope, selection, ticket.clone()))
            .ok()?;
        if let Some(previous) = latest.replace(ticket.clone()) {
            previous.cancel();
        }
        Some(ticket)
    }

    pub(crate) fn cancel_switch(&self) -> bool {
        self.latest
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(SwitchTicket::cancel)
    }

    pub(crate) fn is_foreground(&self, activation: &Activation) -> bool {
        route_is_current(&self.route, activation)
    }

    /// Take the notification stream for the current visit exactly once.
    pub(crate) fn take_notifications(
        &self,
        activation: &Activation,
    ) -> Option<NotificationReceiver> {
        let mut route = self.route.lock().unwrap();
        route.scope(Some(activation))?;
        route.notifications.take()
    }

    pub(crate) fn foreground(&self, activation: &Activation, command: Command) -> bool {
        let latest = self.latest.lock().unwrap();
        if latest.as_ref().is_some_and(SwitchTicket::is_pending) {
            return false;
        }
        self.route
            .lock()
            .unwrap()
            .foreground
            .as_ref()
            .is_some_and(|(visit, commands)| {
                visit == activation
                    && commands
                        .send(WorkerCommand::Foreground(activation.clone(), command))
                        .is_ok()
            })
    }

    pub(crate) fn accepted(&self, worker: WorkerId, command: Command) -> bool {
        self.input.send(Input::Accepted(worker, command)).is_ok()
    }

    pub(crate) async fn check_drafts(&self) -> bool {
        let (reply, result) = oneshot::channel();
        self.input.send(Input::CheckDrafts(reply)).is_ok() && result.await.unwrap_or(false)
    }

    pub(crate) async fn stop(&self, mode: ExitMode) -> bool {
        self.cancel_switch();
        self.request_stop(None, mode).await == StopOutcome::Stopped
    }

    #[cfg(test)]
    pub(crate) async fn stop_foreground(&self, activation: &Activation, mode: ExitMode) -> bool {
        let Some(scope) = self.exit_scope(Some(activation)) else {
            return false;
        };
        self.stop_scoped(scope, mode).await
    }

    pub(crate) fn exit_scope(&self, activation: Option<&Activation>) -> Option<ExitScope> {
        self.route.lock().unwrap().scope(activation)
    }

    #[cfg(test)]
    pub(crate) async fn stop_scoped(&self, scope: ExitScope, mode: ExitMode) -> bool {
        self.stop_scoped_outcome(scope, mode).await == StopOutcome::Stopped
    }

    pub(crate) async fn stop_scoped_outcome(
        &self,
        scope: ExitScope,
        mode: ExitMode,
    ) -> StopOutcome {
        self.request_stop(Some(scope), mode).await
    }

    async fn request_stop(&self, expected: Option<ExitScope>, mode: ExitMode) -> StopOutcome {
        let (reply, result) = oneshot::channel();
        if self.input.send(Input::Stop(expected, mode, reply)).is_err() {
            return StopOutcome::Failed;
        }
        result.await.unwrap_or(StopOutcome::Failed)
    }
}

type Publication = (WorkerId, WorkerEvent<Activation>);

/// Call inside the application's runtime. The verifier may perform REST and
/// catalog preparation but may not change the active catalog selection.
/// If the input closes before saving succeeds, the join returns the remaining
/// account owners. The caller must retain them instead of treating this as a stop.
pub(crate) fn spawn<V, F>(
    verify: V,
    ports: impl FnMut(&Activation) -> ForegroundPorts + Send + 'static,
) -> (
    Handle,
    mpsc::UnboundedReceiver<Event>,
    JoinHandle<Option<UnstoppedAccounts>>,
)
where
    V: FnMut(SessionHandle, Option<SessionHandle>, u64) -> F + Send + 'static,
    F: Future<Output = Result<Option<VerifiedSwitch>, String>> + Send + 'static,
{
    let (input, requests) = mpsc::unbounded_channel();
    let (events, output) = mpsc::unbounded_channel();
    let (publications, worker_events) = mpsc::unbounded_channel();
    let route = Route::default();
    let handle = Handle {
        input,
        latest: Default::default(),
        route: route.clone(),
    };
    let dispatcher = Dispatcher {
        runtime: AccountRuntime::default(),
        draft_publication: DraftPublication::default(),
        tasks: Vec::new(),
        add_rollbacks: Vec::new(),
        pending_add_rollbacks: Vec::new(),
        ended_with_drafts: Vec::new(),
        deferred_expiries: Vec::new(),
        foreground: None,
        owner_reservation: None,
        route,
        events,
        publications,
        ports,
    };
    let run = dispatcher.run(requests, worker_events, verify);
    #[cfg(test)]
    let task = crate::controller::spawn_with_test_catalog(run);
    #[cfg(not(test))]
    let task = tokio::spawn(run);
    (handle, output, task)
}

fn route_is_current(route: &Route, activation: &Activation) -> bool {
    route
        .lock()
        .unwrap()
        .foreground
        .as_ref()
        .is_some_and(|(visit, _)| visit == activation)
}

struct ReadyWorker {
    id: WorkerId,
    started_for_switch: bool,
}

enum WorkerTask {
    Running(JoinHandle<WorkerExit>),
    Held(Box<HeldWorker>),
    Unconfirmed,
}

/// Keeps the owners of unsaved drafts alive if the last dispatcher handle closes.
pub(crate) struct UnstoppedAccounts {
    _runtime: AccountRuntime<Option<SessionHandle>, WorkerSender>,
    _tasks: Vec<(WorkerId, WorkerTask)>,
    _pending_add_rollbacks: Vec<AddRollback>,
}

struct AddRollback {
    handle: SessionHandle,
    source: SessionHandle,
    revision: u64,
    ticket: SwitchTicket,
}

struct Dispatcher<P> {
    runtime: AccountRuntime<Option<SessionHandle>, WorkerSender>,
    draft_publication: DraftPublication,
    tasks: Vec<(WorkerId, WorkerTask)>,
    add_rollbacks: Vec<(WorkerId, AddRollback)>,
    pending_add_rollbacks: Vec<AddRollback>,
    ended_with_drafts: Vec<WorkerId>,
    deferred_expiries: Vec<DeferredExpiry>,
    foreground: Option<Foreground>,
    owner_reservation: Option<WorkerId>,
    route: Route,
    events: mpsc::UnboundedSender<Event>,
    publications: mpsc::UnboundedSender<Publication>,
    ports: P,
}

impl<P: FnMut(&Activation) -> ForegroundPorts + Send> Dispatcher<P> {
    async fn run<V, F>(
        mut self,
        mut input: mpsc::UnboundedReceiver<Input>,
        mut worker_events: mpsc::UnboundedReceiver<Publication>,
        mut verify: V,
    ) -> Option<UnstoppedAccounts>
    where
        V: FnMut(SessionHandle, Option<SessionHandle>, u64) -> F,
        F: Future<Output = Result<Option<VerifiedSwitch>, String>>,
    {
        loop {
            tokio::select! {
                input = input.recv() => match input {
                    Some(Input::Switch(scope, selection, ticket)) => {
                        let current = self.route.lock().unwrap().scope(selection.foreground.as_ref());
                        if !ticket.is_pending() || current != Some(scope) || self.owner_reservation.is_some() {
                            ticket.cancel();
                            continue;
                        }
                        let _ = self.events.send(Event::Busy(true));
                        let verified = verify(
                            selection.target.clone(), selection.expected.clone(), selection.revision,
                        ).await;
                        if ticket.is_pending() {
                            match verified {
                                Ok(Some(candidate)) => {
                                    if let Err(error) = self.switch(selection, ticket.clone(), candidate).await {
                                        let _ = self.events.send(Event::Failed(error));
                                    }
                                }
                                Ok(None) => {}
                                Err(error) => { let _ = self.events.send(Event::Failed(error)); }
                            }
                        }
                        ticket.cancel();
                        let _ = self.events.send(Event::Busy(false));
                    }
                    Some(Input::Manual(selection, reply)) => {
                        if reply.is_closed() {
                            selection.ticket.cancel();
                            continue;
                        }
                        let ticket = selection.ticket.clone();
                        let _ = self.events.send(Event::Busy(true));
                        let result = self.manual_sign_in(selection).await;
                        if ticket.is_cancelled() && let Err(error) = &result {
                            let _ = self.events.send(Event::Failed(error.clone()));
                        }
                        ticket.cancel();
                        if let Ok(Some(ManualSignIn::SessionOnly(visit))) = &result {
                            let visit = visit.clone();
                            if reply.send(result).is_ok() {
                                let _ = self.events.send(Event::SessionOnly(visit));
                            } else {
                                let id = visit.activation.worker_id().clone();
                                self.clear_foreground();
                                self.stop_worker(&id, ExitMode::Save).await;
                            }
                        } else {
                            let _ = reply.send(result);
                        }
                        let _ = self.events.send(Event::Busy(false));
                    }
                    Some(Input::ReserveOwner(identity, sender, reply)) => {
                        let reservation = self.reserve_owner(identity, sender);
                        let _ = reply.send(reservation);
                    }
                    Some(Input::CancelOwner(id)) => {
                        if self.owner_reservation.as_ref() == Some(&id) {
                            self.owner_reservation = None;
                            self.runtime.begin_retire(&id);
                            self.runtime.confirm_stopped(&id);
                        }
                    }
                    Some(Input::FenceOwner(id)) => {
                        if self.owner_reservation.as_ref() == Some(&id) {
                            self.owner_reservation = None;
                            self.keep_unconfirmed_worker(&id);
                        }
                    }
                    Some(Input::AdoptOwner(id, owner, startup, reply)) => {
                        let adoption = self.adopt_owner(id, owner, startup.as_deref()).await;
                        if let Err(OwnerAdoptionError::Rejected(message)) = &adoption {
                            let _ = self.events.send(Event::Failed(message.clone()));
                        }
                        let _ = reply.send(adoption);
                    }
                    Some(Input::Accepted(id, command)) => {
                        if let Some(worker) = self.runtime.worker(&id) {
                            let _ = worker.send(WorkerCommand::Accepted(command));
                        }
                    }
                    Some(Input::CheckDrafts(reply)) => {
                        let _ = reply.send(self.check_drafts().await);
                    }
                    Some(Input::Stop(expected, mode, reply)) => {
                        if expected.is_some_and(|scope| scope != ExitScope(self.route.lock().unwrap().revision)) {
                            let _ = reply.send(StopOutcome::Failed);
                            continue;
                        }
                        let outcome = self.stop_outcome(mode).await;
                        let _ = reply.send(outcome);
                        if outcome == StopOutcome::Stopped {
                            return None;
                        }
                    }
                    None => {
                        if self.stop_all(ExitMode::Save).await {
                            return None;
                        }
                        self.clear_foreground();
                        return Some(UnstoppedAccounts {
                            _runtime: self.runtime,
                            _tasks: self.tasks,
                            _pending_add_rollbacks: self.pending_add_rollbacks,
                        });
                    }
                },
                Some((id, event)) = worker_events.recv() => match event {
                    WorkerEvent::Snapshot(activation, snapshot) => {
                        if activation.worker_id() == &id && route_is_current(&self.route, &activation) {
                            let _ = self.events.send(Event::Snapshot(activation, snapshot));
                        }
                    }
                    WorkerEvent::SessionEnded(deferred) => {
                        if self.tasks.iter().any(|(worker, _)| worker == &id)
                            && let Some(deferred) = deferred
                        {
                            self.deferred_expiries.retain(|pending| {
                                pending.handle.account_key() != deferred.handle.account_key()
                            });
                            self.deferred_expiries.push(deferred);
                        }
                        self.retire_ended_worker(&id).await;
                    }
                },
            }
        }
    }

    fn reserve_owner(
        &mut self,
        identity: OwnerIdentity,
        input: mpsc::UnboundedSender<Input>,
    ) -> Option<OwnerReservation> {
        if self.route.lock().unwrap().foreground.is_some() || self.owner_reservation.is_some() {
            return None;
        }
        let key = AccountKey::new(identity.server.clone(), identity.user.clone());
        let id = self
            .runtime
            .reserve(key, Some(identity.handle.clone()))
            .ok()?;
        self.owner_reservation = Some(id.clone());
        Some(OwnerReservation {
            identity,
            id: Some(id),
            input,
            transfer_requested: false,
        })
    }

    async fn adopt_owner(
        &mut self,
        id: WorkerId,
        owner: Box<TransferredOwner>,
        startup: Option<&local_state::SessionIndex>,
    ) -> Result<Activation, OwnerAdoptionError> {
        assert_eq!(self.owner_reservation.take().as_ref(), Some(&id));
        let handle = owner.identity.handle;
        let selection_is_current =
            || crate::controller::owner_selection_is_current(&handle, startup);
        owner.worker.bind_draft_publication(&self.draft_publication);
        if !selection_is_current() {
            self.tasks
                .push((id.clone(), WorkerTask::Held(owner.worker)));
            return Err(self.reject_stale_adoption(&id).await);
        }
        let route = self.route.clone();
        let events = self.publications.clone();
        let origin = id.clone();
        let Worker { commands, task } = owner.worker.resume_managed(
            self.draft_publication.clone(),
            move |visit| route_is_current(&route, visit),
            move |event| {
                let _ = events.send((origin.clone(), event));
            },
        );
        self.runtime
            .install(&id, commands)
            .expect("the transferred worker owns its reservation");
        self.tasks.push((id.clone(), WorkerTask::Running(task)));
        let mut selection_changed = false;
        self.handoff(&id, handle.clone(), SwitchTicket::default(), || {
            // Confirm with the same catalog predicate at the activation commit.
            // A stale worker never becomes eligible for foreground publication.
            selection_changed = !selection_is_current();
            Ok((!selection_changed).then_some(()))
        })
        .await
        .map_err(OwnerAdoptionError::Rejected)?;
        if selection_changed {
            return Err(self.reject_stale_adoption(&id).await);
        }
        self.foreground
            .as_ref()
            .filter(|visit| visit.activation.worker_id() == &id)
            .map(|visit| visit.activation.clone())
            .ok_or_else(|| {
                OwnerAdoptionError::Rejected("Couldn’t attach the transferred account.".into())
            })
    }

    async fn reject_stale_adoption(&mut self, id: &WorkerId) -> OwnerAdoptionError {
        if self.stop_worker(id, ExitMode::Save).await {
            self.clear_foreground();
            OwnerAdoptionError::SelectionChanged
        } else {
            OwnerAdoptionError::Rejected(
                "The saved sign-in changed and draft recovery is still pending.".into(),
            )
        }
    }

    fn owns_foreground(&self, id: &WorkerId) -> bool {
        self.route
            .lock()
            .unwrap()
            .foreground
            .as_ref()
            .is_some_and(|(activation, _)| activation.worker_id() == id)
    }

    async fn retire_ended_worker(&mut self, id: &WorkerId) {
        if self.owns_foreground(id) {
            self.clear_foreground();
        }
        if !self.stop_worker(id, ExitMode::Save).await
            && self
                .tasks
                .iter()
                .any(|(worker, task)| worker == id && !matches!(task, WorkerTask::Unconfirmed))
            && !self.ended_with_drafts.contains(id)
        {
            self.ended_with_drafts.push(id.clone());
        }
    }

    async fn reserve_manual_worker(
        &mut self,
        key: &AccountKey,
        ticket: &SwitchTicket,
    ) -> Result<Option<WorkerId>, String> {
        if !ticket.is_pending() {
            return Ok(None);
        }
        let id = match self.runtime.reserve(key.clone(), None) {
            Ok(id) => id,
            Err(old) => {
                // Only the matching account's ended worker may be retried here.
                // A ready worker, including another foreground visit, stays live.
                if !self.ended_with_drafts.contains(&old)
                    || self.owns_foreground(&old)
                    || !self.stop_worker(&old, ExitMode::Save).await
                {
                    return Err("A controller still owns this account’s drafts.".into());
                }
                if !ticket.is_pending() {
                    return Ok(None);
                }
                self.runtime
                    .reserve(key.clone(), None)
                    .map_err(|_| "A controller still owns this account’s drafts.".to_owned())?
            }
        };
        Ok(Some(id))
    }

    async fn manual_sign_in(&mut self, selection: ManualSelection) -> ManualResult {
        let ManualSelection {
            scope,
            expected,
            revision,
            client,
            ticket,
        } = selection;
        let (route_revision, session_only) = {
            let route = self.route.lock().unwrap();
            (route.revision, route.session_only)
        };
        if !ticket.is_pending()
            || self.owner_reservation.is_some()
            || session_only
            || scope != ExitScope(route_revision)
            || self
                .foreground
                .as_ref()
                .is_some_and(|visit| Some(&visit.handle) != expected.as_ref())
        {
            return Ok(None);
        }
        if self
            .tasks
            .iter()
            .any(|(_, task)| matches!(task, WorkerTask::Unconfirmed))
        {
            return Err("Couldn’t confirm that the previous account controller stopped.".into());
        }
        let key = AccountKey::new(client.server(), client.me().id.as_str());
        // Hold the canonical account before any catalog mutation. Unlike an
        // ordinary switch, reauthentication must never silently replace a worker.
        let reserved = match self.reserve_manual_worker(&key, &ticket).await {
            Ok(Some(reserved)) => reserved,
            Ok(None) => return Ok(None),
            Err(error) if self.foreground.is_some() => return Err(error),
            Err(error) => {
                let old = match self.runtime.reserve(key.clone(), None) {
                    Err(old) if self.ended_with_drafts.contains(&old) => old,
                    Ok(unused) => {
                        self.runtime.begin_retire(&unused);
                        self.runtime.confirm_stopped(&unused);
                        return Err(error);
                    }
                    Err(_) => return Err(error),
                };
                return self
                    .reauthenticate_ended(key, old, client, expected, revision, ticket)
                    .await;
            }
        };
        let deferred = self.deferred_expiries.iter().position(|pending| {
            self.foreground.is_none()
                && pending.matches(&client)
                && (pending.replacement.is_some() || expected.as_ref() == Some(&pending.handle))
        });
        let mut added = None;
        let (prepared, ticket) = if let Some(position) = deferred {
            let pending = &mut self.deferred_expiries[position];
            if let Some(replacement) = &pending.replacement {
                let prepared =
                    retry_deferred_reauth(replacement, expected.as_ref(), revision, &ticket).await;
                (prepared, ticket)
            } else {
                let prepared =
                    runtime::prepare_after_deferred_expiry(client, pending, revision, || {
                        ticket.claim()
                    });
                // The replacement already claimed the user's ticket. Finish
                // starting and attaching it under dispatcher ownership.
                (prepared, SwitchTicket::default())
            }
        } else {
            let exclusive =
                self.foreground.is_none() && self.tasks.is_empty() && expected.is_none();
            let prepared = runtime::prepare_manual_account(
                client,
                expected.as_ref(),
                revision,
                exclusive,
                || ticket.begin_preparation(),
                |handle| added = Some(handle),
            );
            (prepared, ticket)
        };
        let prepared = match prepared {
            Ok(Some(PreparedManual::SessionOnly(account, proof))) => {
                return self
                    .start_session_only(reserved, account, proof, ticket)
                    .await;
            }
            other => other,
        };
        // No writer was opened. This dispatcher is the sole registry owner and
        // installs the exact generation before yielding to a worker startup.
        self.runtime.begin_retire(&reserved);
        self.runtime.confirm_stopped(&reserved);
        let mut worker_id = None;
        let mut starting = false;
        let result = async {
            let Some(PreparedManual::Remembered(account, proof)) = prepared? else {
                return Ok(None);
            };
            let target = proof.handle().clone();
            starting = true;
            let Some(worker) = self
                .ready_worker(key, target.clone(), account, &ticket)
                .await?
            else {
                return Ok(None);
            };
            let id = worker.id.clone();
            worker_id = Some(id.clone());
            if let (Some(handle), Some(source)) = (added.take(), expected.as_ref()) {
                self.add_rollbacks.push((
                    id.clone(),
                    AddRollback {
                        handle,
                        source: source.clone(),
                        revision,
                        ticket: ticket.clone(),
                    },
                ));
            }
            let completion = self
                .complete_selection(worker, target.clone(), ticket.clone(), || proof.commit())
                .await;
            if ticket.is_cancelled()
                && self
                    .pending_add_rollbacks
                    .iter()
                    .any(|rollback| rollback.handle == target)
            {
                return Err("Couldn’t remove the cancelled sign-in credentials.".into());
            }
            completion?;
            Ok(self
                .foreground
                .as_ref()
                .filter(|visit| visit.activation.worker_id() == &id)
                .map(|visit| ManualSignIn::Remembered(visit.activation.clone())))
        }
        .await;

        if matches!(&result, Ok(Some(ManualSignIn::Remembered(_))))
            && let Some(position) = deferred
        {
            self.deferred_expiries.swap_remove(position);
        }
        if let Some(id) = worker_id {
            if !ticket.is_cancelled() {
                self.add_rollbacks.retain(|(owner, _)| owner != &id);
            }
        } else if (!starting || result.is_ok())
            && ticket.is_cancelled()
            && let (Some(handle), Some(source)) = (added, expected.as_ref())
        {
            self.finish_add_rollback(AddRollback {
                handle,
                source: source.clone(),
                revision,
                ticket,
            })?;
        }
        result
    }

    async fn reauthenticate_ended(
        &mut self,
        key: AccountKey,
        old: WorkerId,
        client: mm_client::Client,
        expected: Option<SessionHandle>,
        revision: u64,
        ticket: SwitchTicket,
    ) -> ManualResult {
        const HELD: &str = "A controller still owns this account’s drafts.";
        if !ticket.is_pending() || self.owns_foreground(&old) {
            return Ok(None);
        }
        let position = self
            .tasks
            .iter()
            .position(|(id, _)| id == &old)
            .ok_or(HELD)?;
        match &mut self.tasks[position].1 {
            WorkerTask::Running(task) => {
                if !task.is_finished() {
                    let commands = self.runtime.worker(&old).ok_or(HELD)?;
                    let (reply, parked) = oneshot::channel();
                    if commands
                        .send(WorkerCommand::ParkExpiredForReauth(client.clone(), reply))
                        .is_err()
                        || !parked.await.unwrap_or(false)
                    {
                        return Err(HELD.into());
                    }
                }
                let (_, WorkerTask::Running(task)) = self.tasks.swap_remove(position) else {
                    unreachable!()
                };
                let exit = task.await.ok();
                self.record_worker_exit(&old, exit);
            }
            WorkerTask::Held(_) => {}
            WorkerTask::Unconfirmed => return Err(HELD.into()),
        }
        let Some(position) = self.tasks.iter().position(|(id, _)| id == &old) else {
            return Err(HELD.into());
        };
        let WorkerTask::Held(held) = &mut self.tasks[position].1 else {
            return Err(HELD.into());
        };
        if !held.prepare_retained_reauth(&client) {
            return Err(HELD.into());
        }
        let candidate = if let Some(selected) = expected {
            // A concurrent selection can win while our provisional writer is
            // open. Recheck that exact generation after the manual login.
            if !held.can_retry_selected_retained(&selected, revision)
                || !held.confirms_retained_continuity(&selected)
            {
                return Err(HELD.into());
            }
            if !ticket.begin_preparation() {
                return Ok(None);
            }
            let Some(prepared) = AccountSwitch::prepare(&selected, Some(&selected), revision)
                .map_err(|error| error.to_string())?
            else {
                return Ok(None);
            };
            let saved = prepared.saved();
            if saved.server != client.server() || saved.user_id != client.me().id {
                return Err(HELD.into());
            }
            let verified = match resume_prepared(&prepared).await {
                Ok(resumed) => {
                    let Some((mut account, proof)) = prepared
                        .verify(resumed)
                        .map_err(|error| error.to_string())?
                    else {
                        return Ok(None);
                    };
                    if !ticket.is_pending() {
                        return Ok(None);
                    }
                    if !held.authorize_selected_retained_retry(&mut account, revision) {
                        return Err(HELD.into());
                    }
                    Ok(Some((account, proof)))
                }
                Err(error)
                    if error.is_unauthorized()
                        && held.can_resume_retained(&selected)
                        && saved.token != client.token() =>
                {
                    if !ticket.is_pending() {
                        return Ok(None);
                    }
                    held.replace_revoked_selected(&selected, revision, client)
                }
                Err(error) => return Err(error.to_string()),
            };
            let Some((account, proof)) = verified.map_err(|error| error.to_string())? else {
                return Ok(None);
            };
            VerifiedSwitch {
                target: proof.handle().clone(),
                account,
                confirm: Box::new(move || proof.commit()),
            }
        } else {
            let Some(PreparedManual::Remembered(account, proof)) = runtime::prepare_manual_account(
                client,
                None,
                revision,
                false,
                || ticket.begin_preparation(),
                |_| {},
            )?
            else {
                return Ok(None);
            };
            if !held.authorize_retained_reauth(&account) {
                return Err(HELD.into());
            }
            VerifiedSwitch {
                target: proof.handle().clone(),
                account,
                confirm: Box::new(move || proof.commit()),
            }
        };
        Ok(self
            .select_retained_worker(key, old, position, candidate, ticket)
            .await?
            .map(ManualSignIn::Remembered))
    }

    async fn select_retained_worker(
        &mut self,
        key: AccountKey,
        old: WorkerId,
        position: usize,
        candidate: VerifiedSwitch,
        ticket: SwitchTicket,
    ) -> Result<Option<Activation>, String> {
        let VerifiedSwitch {
            target,
            account,
            confirm,
        } = candidate;
        if !ticket.is_pending() {
            return Ok(None);
        }
        if self.add_rollbacks.iter().any(|(owner, _)| owner == &old) {
            return Err("The cancelled account still needs to finish saving its drafts.".into());
        }
        let WorkerTask::Held(held) = &mut self.tasks[position].1 else {
            unreachable!()
        };
        if !self
            .draft_publication
            .sync_scope(|| held.reauthenticate_retained(account))
        {
            return Err("Couldn’t open the verified account’s drafts. Retry when local storage is available.".into());
        }
        let previous = self.foreground.clone();
        let detached = match &previous {
            Some(previous) => {
                let detached = self.deactivate(&previous.activation).await;
                self.clear_foreground();
                detached
            }
            None => true,
        };
        let WorkerTask::Held(held) = &mut self.tasks[position].1 else {
            unreachable!()
        };
        let confirmed = held
            .confirm_retained_reauth(|| {
                if !detached {
                    Err("Couldn’t detach the previous account.".into())
                } else if ticket.claim() {
                    confirm().map_err(|error| error.to_string())
                } else {
                    Ok(None)
                }
            })
            .await;
        match confirmed {
            Ok(Some(())) => {}
            other => {
                if detached && let Some(previous) = previous {
                    self.restore(previous).await?;
                }
                return other.map(|_| None);
            }
        }

        // The actor behind `old` was joined before staging. Replace its
        // reservation and publish only after the catalog selection committed.
        assert!(self.runtime.confirm_stopped(&old));
        let (_, WorkerTask::Held(mut held)) = self.tasks.swap_remove(position) else {
            unreachable!()
        };
        self.ended_with_drafts.retain(|id| id != &old);
        let id = self
            .runtime
            .reserve(key, Some(target.clone()))
            .expect("the parked worker was the only reservation for this account");
        held.commit_retained_reauth();
        let route = self.route.clone();
        let publications = self.publications.clone();
        let source = id.clone();
        let worker = held.resume_managed(
            self.draft_publication.clone(),
            move |visit| route_is_current(&route, visit),
            move |event| {
                let _ = publications.send((source.clone(), event));
            },
        );
        let ready = self.register_start(id, Ok(worker))?;
        let activation = self
            .runtime
            .prepare_activation(&ready.id)
            .expect("the confirmed retained-draft owner was just registered");
        self.runtime
            .commit_activation(&activation, || Ok::<_, String>(Some(())))?;
        self.attach(activation.clone(), target).await?;
        Ok(Some(activation))
    }

    async fn start_session_only(
        &mut self,
        id: WorkerId,
        account: VerifiedAccount,
        proof: SessionOnlySelection,
        ticket: SwitchTicket,
    ) -> ManualResult {
        if !ticket.is_pending() {
            self.runtime.begin_retire(&id);
            self.runtime.confirm_stopped(&id);
            return Ok(None);
        }
        self.start_reserved_worker(id.clone(), account).await?;
        let result = self.activate_session_only(&id, proof, ticket).await;
        if !self.owns_foreground(&id) && !self.stop_worker(&id, ExitMode::Save).await {
            return Err("The account controller still owns its draft writer.".into());
        }
        result
    }

    async fn activate_session_only(
        &mut self,
        id: &WorkerId,
        proof: SessionOnlySelection,
        ticket: SwitchTicket,
    ) -> ManualResult {
        let activation = self
            .runtime
            .prepare_activation(id)
            .ok_or("The account controller is no longer ready.")?;
        if !ticket.claim() {
            self.runtime.cancel_activation(&activation);
            return Ok(None);
        }
        let committed = self
            .runtime
            .commit_activation(&activation, || proof.commit())
            .map_err(|error| error.to_string())?;
        if committed.is_none() {
            return Ok(None);
        }
        let ports = self.attach_worker(&activation, true).await?;
        Ok(Some(ManualSignIn::SessionOnly(SessionOnlyVisit {
            activation,
            ports,
        })))
    }

    async fn switch(
        &mut self,
        request: Selection,
        ticket: SwitchTicket,
        candidate: VerifiedSwitch,
    ) -> Result<(), String> {
        if candidate.target != request.target {
            return Err("The verified account selection changed.".into());
        }
        let (server, user) = candidate.account.identity();
        let key = AccountKey::new(server, user);
        let retained = self.tasks.iter().enumerate().find_map(|(position, (id, task))| {
            (self.ended_with_drafts.contains(id)
                && matches!(task, WorkerTask::Held(held) if held.can_resume_retained(&candidate.target)))
            .then(|| (position, id.clone()))
        });
        if let Some((position, old)) = retained {
            return self
                .select_retained_worker(key, old, position, candidate, ticket)
                .await
                .map(|_| ());
        }
        let Some(worker) = self
            .ready_worker(key, request.target.clone(), candidate.account, &ticket)
            .await?
        else {
            return Ok(());
        };
        self.complete_selection(worker, request.target, ticket, candidate.confirm)
            .await
    }

    async fn complete_selection(
        &mut self,
        worker: ReadyWorker,
        target: SessionHandle,
        ticket: SwitchTicket,
        confirm: impl FnOnce() -> local_state::Result<Option<()>> + Send,
    ) -> Result<(), String> {
        let result = self.handoff(&worker.id, target, ticket, confirm).await;
        // A startup belongs to its switch until its first foreground visit.
        // On cancellation keep established background controllers running.
        if worker.started_for_switch
            && !self.owns_foreground(&worker.id)
            && !self.stop_worker(&worker.id, ExitMode::Save).await
            && result.is_ok()
        {
            return Err("The account controller still owns its draft writer.".into());
        }
        result
    }

    async fn handoff(
        &mut self,
        id: &WorkerId,
        target: SessionHandle,
        ticket: SwitchTicket,
        confirm: impl FnOnce() -> local_state::Result<Option<()>> + Send,
    ) -> Result<(), String> {
        if !ticket.is_pending() {
            return Ok(());
        }
        let Some(next) = self.runtime.prepare_activation(id) else {
            return Err("The account controller is no longer ready.".into());
        };

        let previous = self.foreground.clone();
        if let Some(previous) = &previous {
            if !self.deactivate(&previous.activation).await {
                self.runtime.cancel_activation(&next);
                self.clear_foreground();
                return Err("Couldn’t detach the previous account.".into());
            }
            self.clear_foreground();
        }

        // Cancellation and commit have a single linearization point. The
        // registry is exclusively owned here for the synchronous catalog CAS.
        let result = if ticket.claim() {
            self.runtime.commit_activation(&next, confirm)
        } else {
            self.runtime.cancel_activation(&next);
            Ok(None)
        };
        match result {
            Ok(Some(())) => self.attach(next, target).await,
            not_committed => {
                if let Some(previous) = previous {
                    self.restore(previous).await?;
                }
                not_committed.map(|_| ()).map_err(|error| error.to_string())
            }
        }
    }

    async fn ready_worker(
        &mut self,
        key: AccountKey,
        generation: SessionHandle,
        account: VerifiedAccount,
        ticket: &SwitchTicket,
    ) -> Result<Option<ReadyWorker>, String> {
        if !ticket.is_pending() {
            return Ok(None);
        }
        if let Some(id) = self.runtime.ready_for(&key, &Some(generation.clone())) {
            return Ok(Some(ReadyWorker {
                id: id.clone(),
                started_for_switch: false,
            }));
        }
        let id = match self.runtime.reserve(key.clone(), Some(generation.clone())) {
            Ok(id) => id,
            Err(old) => {
                if self.owns_foreground(&old) || !self.stop_worker(&old, ExitMode::Save).await {
                    return Err("The previous controller still owns this account’s drafts.".into());
                }
                self.runtime
                    .reserve(key, Some(generation))
                    .map_err(|_| "The previous controller still owns this account.".to_owned())?
            }
        };
        if !ticket.is_pending() {
            self.runtime.begin_retire(&id);
            self.runtime.confirm_stopped(&id);
            return Ok(None);
        }

        self.start_reserved_worker(id, account).await.map(Some)
    }

    async fn start_reserved_worker(
        &mut self,
        id: WorkerId,
        account: VerifiedAccount,
    ) -> Result<ReadyWorker, String> {
        let route = self.route.clone();
        let events = self.publications.clone();
        let reserved = id.clone();
        let started = runtime::start(
            account,
            self.draft_publication.clone(),
            move |visit| route_is_current(&route, visit),
            move |event| {
                let _ = events.send((reserved.clone(), event));
            },
        )
        .await;
        self.register_start(id, started)
    }

    fn register_start(
        &mut self,
        id: WorkerId,
        started: Result<Worker<Activation>, StartFailure>,
    ) -> Result<ReadyWorker, String> {
        match started {
            Ok(Worker { commands, task }) => {
                self.runtime
                    .install(&id, commands)
                    .expect("dispatcher owns this worker reservation until startup completes");
                self.tasks.push((id.clone(), WorkerTask::Running(task)));
                Ok(ReadyWorker {
                    id,
                    started_for_switch: true,
                })
            }
            Err(StartFailure { message, exit }) => {
                self.runtime.begin_retire(&id);
                self.record_worker_exit(&id, exit.ok());
                Err(message)
            }
        }
    }

    async fn deactivate(&mut self, activation: &Activation) -> bool {
        let Some(commands) = self.runtime.foreground(activation) else {
            return false;
        };
        let (reply, acknowledged) = oneshot::channel();
        commands
            .send(WorkerCommand::Deactivate(activation.clone(), reply))
            .is_ok()
            && acknowledged.await.unwrap_or(false)
    }

    fn clear_foreground(&mut self) {
        self.route.lock().unwrap().replace(None, false);
        self.foreground = None;
        let _ = self.events.send(Event::Foreground(None));
    }

    async fn attach(
        &mut self,
        activation: Activation,
        handle: SessionHandle,
    ) -> Result<(), String> {
        let ports = self.attach_worker(&activation, false).await?;
        let foreground = Foreground {
            activation,
            handle,
            ports,
        };
        self.foreground = Some(foreground.clone());
        let _ = self.events.send(Event::Foreground(Some(foreground)));
        Ok(())
    }

    async fn attach_worker(
        &mut self,
        activation: &Activation,
        session_only: bool,
    ) -> Result<ForegroundPorts, String> {
        let Some(commands) = self.runtime.foreground(activation).cloned() else {
            return Err("The selected account controller stopped.".into());
        };
        let mut ports = (self.ports)(activation);
        ports.notifications = None;
        let (sender, receiver) = mpsc::channel(NOTIFICATION_CAPACITY);
        // Keep the only sender on the worker side. Deactivate drops it
        // before acknowledging, even if an old foreground frame is retained.
        let worker_ports = ForegroundPorts {
            notifications: Some(sender),
            ..ports.clone()
        };
        let (reply, acknowledged) = oneshot::channel();
        self.route
            .lock()
            .unwrap()
            .replace(Some((activation.clone(), commands.clone())), session_only);
        if !commands
            .send(WorkerCommand::Activate(
                activation.clone(),
                worker_ports,
                reply,
            ))
            .is_ok()
            || !acknowledged.await.unwrap_or(false)
        {
            self.clear_foreground();
            return Err("Couldn’t attach the selected account.".into());
        }
        self.route.lock().unwrap().notifications = Some(receiver);
        Ok(ports)
    }

    async fn restore(&mut self, previous: Foreground) -> Result<(), String> {
        let activation = self
            .runtime
            .prepare_activation(previous.activation.worker_id())
            .ok_or("The previous account controller stopped.")?;
        let restored = self
            .runtime
            .commit_activation(&activation, || Ok::<_, String>(Some(())))?;
        if restored.is_none() {
            return Err("Couldn’t restore the previous account.".into());
        }
        self.attach(activation, previous.handle).await
    }

    async fn check_drafts(&mut self) -> bool {
        let mut ready = self.owner_reservation.is_none();
        #[cfg(test)]
        if !ready {
            eprintln!("CheckDrafts: dispatcher has an owner reservation");
        }
        let ids: Vec<_> = self.tasks.iter().map(|(id, _)| id.clone()).collect();
        for id in ids {
            #[cfg(test)]
            let owner = if self.owns_foreground(&id) {
                "foreground"
            } else {
                "background"
            };
            let running = self
                .tasks
                .iter()
                .find(|(owner, _)| owner == &id)
                .is_some_and(
                    |(_, task)| matches!(task, WorkerTask::Running(task) if !task.is_finished()),
                );
            if !running {
                let saved = self.stop_worker(&id, ExitMode::Save).await;
                #[cfg(test)]
                if !saved {
                    eprintln!("CheckDrafts: could not stop a non-running {owner} worker");
                }
                ready &= saved;
                continue;
            }
            let Some(worker) = self.runtime.worker(&id) else {
                #[cfg(test)]
                eprintln!("CheckDrafts: no registered {owner} worker");
                ready = false;
                continue;
            };
            let (reply, saved) = oneshot::channel();
            let saved = if worker.send(WorkerCommand::CheckDrafts(reply)).is_ok() {
                saved.await.ok()
            } else {
                None
            };
            #[cfg(test)]
            match saved {
                Some(true) => {}
                Some(false) => eprintln!("CheckDrafts: {owner} worker did not confirm the save"),
                None => eprintln!("CheckDrafts: no reply from the {owner} worker"),
            }
            ready &= saved.unwrap_or(false);
        }
        ready
    }

    fn finish_add_rollback(&mut self, rollback: AddRollback) -> Result<(), String> {
        let result =
            runtime::forget_cancelled_add(&rollback.handle, &rollback.source, rollback.revision);
        if result.is_err() {
            self.pending_add_rollbacks.push(rollback);
        }
        result
    }

    fn retry_add_rollbacks(&mut self) -> bool {
        let mut complete = true;
        for rollback in std::mem::take(&mut self.pending_add_rollbacks) {
            if let Err(error) = self.finish_add_rollback(rollback) {
                let _ = self.events.send(Event::Failed(error));
                complete = false;
            }
        }
        complete
    }

    async fn stop_outcome(&mut self, mode: ExitMode) -> StopOutcome {
        // A pending catalog retry must go through Save even if the catalog has recovered.
        if mode == ExitMode::DiscardUnwritten && !self.pending_add_rollbacks.is_empty() {
            return StopOutcome::CatalogUnavailable;
        }
        if self.stop_all(mode).await {
            StopOutcome::Stopped
        } else if self.pending_add_rollbacks.is_empty() {
            StopOutcome::Failed
        } else {
            StopOutcome::CatalogUnavailable
        }
    }

    async fn stop_all(&mut self, mode: ExitMode) -> bool {
        let discarding = mode == ExitMode::DiscardUnwritten;
        if self.owner_reservation.is_some() {
            return false;
        }
        let mut ready = self.reap_finished_workers().await;
        if discarding {
            // Finished tasks may still be listed as Running until their join is read.
            if !ready || self.has_unconfirmed_worker() || !self.pending_add_rollbacks.is_empty() {
                return false;
            }
            // Acceptance is the cutoff for every current writer, before any
            // single worker can hold up the serial stop sequence.
            self.draft_publication.revoke();
            self.draft_publication = DraftPublication::default();
        }
        if mode == ExitMode::Save {
            // Even a failed cleanup for a stopped worker must not skip the
            // draft checks for the other owners.
            ready &= self.check_drafts().await;
            ready &= self.reap_finished_workers().await;
        }
        // Catalog cleanup can recover while a writer still refuses Save.
        ready &= self.retry_add_rollbacks();
        if !discarding && (!ready || self.has_unconfirmed_worker()) {
            return false;
        }
        let foreground = self
            .route
            .lock()
            .unwrap()
            .foreground
            .as_ref()
            .map(|(activation, _)| activation.worker_id().clone());
        let ids: Vec<_> = self
            .tasks
            .iter()
            .map(|(id, _)| id.clone())
            .filter(|id| Some(id) != foreground.as_ref())
            .collect();
        if discarding {
            self.clear_foreground();
        }
        for id in ids {
            ready &= self.stop_worker(&id, mode).await;
            if !discarding && !ready {
                return false;
            }
        }
        if let Some(id) = foreground {
            ready &= self.stop_worker(&id, mode).await;
        } else if !discarding {
            self.clear_foreground();
        }
        ready
    }

    fn has_unconfirmed_worker(&self) -> bool {
        self.tasks
            .iter()
            .any(|(_, task)| matches!(task, WorkerTask::Unconfirmed))
    }

    async fn reap_finished_workers(&mut self) -> bool {
        let mut position = 0;
        let mut confirmed = true;
        while let Some((_, task)) = self.tasks.get(position) {
            if !matches!(task, WorkerTask::Running(task) if task.is_finished()) {
                position += 1;
                continue;
            }
            let (id, WorkerTask::Running(task)) = self.tasks.swap_remove(position) else {
                unreachable!()
            };
            if self.owns_foreground(&id) {
                self.clear_foreground();
            }
            self.runtime.begin_retire(&id);
            let exit = task.await.ok();
            let held = matches!(exit, Some(WorkerExit::DraftsHeld(_)));
            confirmed &= self.record_worker_exit(&id, exit) || held;
        }
        confirmed
    }

    async fn stop_worker(&mut self, id: &WorkerId, mode: ExitMode) -> bool {
        let Some(position) = self.tasks.iter().position(|(worker, _)| worker == id) else {
            return false;
        };
        let foreground = self.owns_foreground(id);
        if !foreground {
            self.runtime.begin_retire(id);
        }
        if let WorkerTask::Running(task) = &self.tasks[position].1
            && !task.is_finished()
        {
            let Some(commands) = self.runtime.worker(id) else {
                return false;
            };
            let (reply, result) = oneshot::channel();
            if commands.send(WorkerCommand::Stop(mode, reply)).is_ok()
                && matches!(result.await, Ok(false))
                && !task.is_finished()
            {
                #[cfg(test)]
                if mode == ExitMode::Save {
                    eprintln!(
                        "Stop(Save): {} worker did not confirm the save",
                        if foreground {
                            "foreground"
                        } else {
                            "background"
                        }
                    );
                }
                // Save was refused. Keep the live editor and its Quit scope
                // so the window can report the failure and retry.
                return false;
            }
        }
        if foreground {
            self.clear_foreground();
            self.runtime.begin_retire(id);
        }
        let (_, task) = self.tasks.swap_remove(position);
        let exit = match task {
            WorkerTask::Running(task) => task.await.ok(),
            WorkerTask::Held(worker) => Some(worker.finish(mode).await),
            WorkerTask::Unconfirmed => None,
        };
        self.record_worker_exit(id, exit)
    }

    fn record_worker_exit(&mut self, id: &WorkerId, exit: Option<WorkerExit>) -> bool {
        match exit {
            Some(WorkerExit::Stopped(saved)) => {
                let confirmed = self.runtime.confirm_stopped(id);
                if confirmed {
                    self.ended_with_drafts.retain(|worker| worker != id);
                }
                if confirmed
                    && let Some(index) =
                        self.add_rollbacks.iter().position(|(owner, _)| owner == id)
                {
                    let (_, rollback) = self.add_rollbacks.swap_remove(index);
                    if rollback.ticket.is_cancelled() {
                        let outcome = if saved {
                            self.finish_add_rollback(rollback)
                        } else {
                            Err("Couldn’t save the cancelled account’s drafts. Its sign-in was kept.".into())
                        };
                        if let Err(error) = outcome {
                            let _ = self.events.send(Event::Failed(error));
                            return false;
                        }
                    }
                }
                confirmed && saved
            }
            Some(WorkerExit::DraftsHeld(worker)) => {
                self.tasks.push((id.clone(), WorkerTask::Held(worker)));
                false
            }
            None => {
                self.keep_unconfirmed_worker(id);
                false
            }
        }
    }

    fn keep_unconfirmed_worker(&mut self, id: &WorkerId) {
        self.ended_with_drafts.retain(|worker| worker != id);
        self.runtime.begin_retire(id);
        self.tasks.push((id.clone(), WorkerTask::Unconfirmed));
    }
}

#[cfg(test)]
#[path = "account_dispatch/tests.rs"]
pub(crate) mod tests;
