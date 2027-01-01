//! The dispatcher owns worker registration and foreground activation. A worker
//! owns one verified account, including its writer and background results.

#[cfg(test)]
use super::session_binding::{self, Catalog};
#[cfg(test)]
use super::spawn_with_test_catalog as spawn_account_worker;
use super::{
    Client, ClientSlot, Command, Controller, DraftWriter, ForegroundNavigation, Navigation,
    ReadOrder, RuntimeBinding, Snapshot, Visibility, draft_handoff, open_sessions, posting_access,
    session_binding::switch::{PreparedSwitch, SwitchSelection},
};
use crate::draft_io::{DraftFence, DraftPublication, ExitMode};
use local_state::{SavedSession, SessionHandle};
use std::{
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};
#[cfg(not(test))]
use tokio::spawn as spawn_account_worker;
use tokio::{
    sync::{mpsc, oneshot},
    task::{JoinError, JoinHandle},
    time::{MissedTickBehavior, interval},
};

pub(crate) struct AccountSwitch(PreparedSwitch);

impl AccountSwitch {
    pub(crate) fn prepare(
        target: &SessionHandle,
        expected: Option<&SessionHandle>,
        revision: u64,
    ) -> local_state::Result<Option<Self>> {
        open_sessions()?
            .prepare_switch(target, expected, revision)
            .map(|switch| switch.map(Self))
    }

    pub(crate) fn verify_manual(self, client: Client) -> Result<Option<PreparedManual>, String> {
        self.verify(client)
            .map_err(|error| error.to_string())
            .map(|result| {
                result.map(|(mut account, proof)| {
                    account.manual_sign_in = true;
                    PreparedManual::Remembered(account, proof)
                })
            })
    }

    pub(crate) fn saved(&self) -> &SavedSession {
        self.0.saved()
    }

    pub(crate) fn into_handle(self) -> SessionHandle {
        self.0.into_handle()
    }

    /// Mint a background worker binding and a separate conditional selection.
    pub(crate) fn verify(
        self,
        client: Client,
    ) -> local_state::Result<Option<(VerifiedAccount, VerifiedSwitch)>> {
        if client.token() != self.0.saved().token.as_str()
            || client.is_login_session() != self.0.saved().login_session
        {
            return Err(local_state::Error::InvalidSessionRecord);
        }
        let verified = open_sessions()?.verify_switch(self.0, client.server(), &client.me().id)?;
        Ok(verified.map(|(binding, selection)| {
            (
                VerifiedAccount {
                    client,
                    binding,
                    manual_sign_in: false,
                },
                VerifiedSwitch(selection),
            )
        }))
    }
}

#[cfg(test)]
pub(super) fn fixture_remembered_binding(
    client: &Client,
    handle: &SessionHandle,
) -> RuntimeBinding {
    let index = open_sessions().unwrap().index().unwrap();
    AccountSwitch::prepare(handle, index.active.as_ref(), index.active_revision)
        .unwrap()
        .unwrap()
        .verify(client.clone())
        .unwrap()
        .unwrap()
        .0
        .binding
}

pub(crate) struct VerifiedSwitch(SwitchSelection);

impl VerifiedSwitch {
    /// Use the exact generation when reserving or reusing the worker.
    pub(crate) fn handle(&self) -> &SessionHandle {
        self.0.handle()
    }

    /// Run only inside the registry's serialized commit_activation closure.
    pub(crate) fn commit(self) -> local_state::Result<Option<()>> {
        open_sessions()?.commit_switch(self.0)
    }
}

#[cfg(test)]
impl session_binding::switch::SwitchCatalog for super::send_tests::credentials::FakeCatalog {
    fn set_active_if(
        &self,
        target: &SessionHandle,
        expected: Option<&SessionHandle>,
        revision: u64,
    ) -> local_state::Result<bool> {
        if let Some(selected) =
            super::send_tests::credentials::set_shared_active_if(target, expected, revision)
        {
            return Ok(selected);
        }
        let index = self.index()?;
        if index.active.as_ref() != expected || index.active_revision != revision {
            return Ok(false);
        }
        self.set_active(target)
    }
}

pub(crate) struct VerifiedAccount {
    client: Client,
    binding: RuntimeBinding,
    manual_sign_in: bool,
}

impl VerifiedAccount {
    pub(crate) fn identity(&self) -> (&str, &str) {
        (self.client.server(), &self.client.me().id)
    }

    pub(crate) fn username(&self) -> &str {
        &self.client.me().username
    }
}

pub(crate) enum PreparedManual {
    Remembered(VerifiedAccount, VerifiedSwitch),
    SessionOnly(VerifiedAccount, SessionOnlySelection),
}

pub(crate) struct SessionOnlySelection {
    binding: RuntimeBinding,
    revision: u64,
}

impl SessionOnlySelection {
    pub(crate) fn commit(self) -> local_state::Result<Option<()>> {
        use super::session_binding::Activation;
        let index = manual_catalog()?.index()?;
        if index.active.is_some() || index.active_revision != self.revision {
            return Ok(None);
        }
        match open_sessions()?.activate(&self.binding)? {
            Activation::SessionOnly => Ok(Some(())),
            Activation::Stale => Ok(None),
            Activation::Selected => Err(local_state::Error::InvalidSessionRecord),
        }
    }
}

#[derive(Clone)]
pub(super) struct RetainedContinuity(
    #[cfg(not(test))] local_state::SessionContinuity,
    #[cfg(test)] super::send_tests::credentials::FixtureContinuity,
);

#[cfg(test)]
pub(super) use super::send_tests::credentials::FixtureRestoreReceipt as RetainedRestoreReceipt;
#[cfg(not(test))]
pub(super) use local_state::{RetainedDraftRestore, RetainedRestoreReceipt};

#[cfg(test)]
pub(super) enum RetainedDraftRestore {
    Restored,
    DraftOccupied,
    Stale,
    SyncUnconfirmed(RetainedRestoreReceipt),
}

impl RetainedContinuity {
    #[cfg(test)]
    pub(super) fn capture(binding: &RuntimeBinding) -> Option<Self> {
        let handle = binding.remembered_handle()?;
        manual_catalog()
            .and_then(|catalog| catalog.continuity(handle))
            .ok()
            .flatten()
            .map(Self)
    }

    pub(super) fn confirms(&self, binding: &RuntimeBinding) -> bool {
        binding
            .remembered_handle()
            .is_some_and(|handle| self.confirms_handle(handle))
    }

    pub(super) fn restore_into_empty(
        &self,
        handle: &SessionHandle,
        revision: u64,
        store: &mut super::LocalState,
        address: &local_state::DraftAddress,
        text: &str,
    ) -> local_state::Result<RetainedDraftRestore> {
        manual_catalog()?.restore_retained_draft(&self.0, handle, revision, store, address, text)
    }

    pub(super) fn confirm_restore(
        &self,
        store: &super::LocalState,
        receipt: &RetainedRestoreReceipt,
    ) -> local_state::Result<RetainedDraftRestore> {
        manual_catalog()?.confirm_retained_restore(&self.0, store, receipt)
    }

    fn confirms_handle(&self, handle: &SessionHandle) -> bool {
        manual_catalog()
            .and_then(|catalog| catalog.confirms_continuity(&self.0, handle))
            .unwrap_or(false)
    }
}

pub(super) fn open_writer_state(
    sessions: &super::Sessions<super::RuntimeCatalog>,
    binding: &RuntimeBinding,
    client: &Client,
) -> local_state::Result<Option<(super::LocalState, Option<RetainedContinuity>)>> {
    let Some(handle) = binding.remembered_handle() else {
        return sessions
            .open_local_state(binding)
            .map(|store| store.map(|store| (store, None)));
    };
    let catalog = manual_catalog()?;
    let user = &client.me().id;
    #[cfg(not(test))]
    return catalog
        .open_local_state_with_continuity(handle, client.server(), user)
        .map(|opened| opened.map(|(store, proof)| (store, Some(RetainedContinuity(proof)))));
    #[cfg(test)]
    catalog
        .open_local_state_with_continuity(handle, client.server(), user)
        .map(|opened| opened.map(|(store, proof)| (store, proof.map(RetainedContinuity))))
}

fn manual_catalog() -> local_state::Result<super::RuntimeCatalog> {
    #[cfg(not(test))]
    return super::RuntimeCatalog::open();
    #[cfg(test)]
    Ok(super::RuntimeCatalog::default())
}

/// Retire the exact credential created by a cancelled Add, preserving local work.
pub(crate) fn forget_cancelled_add(
    handle: &SessionHandle,
    source: &SessionHandle,
    revision: u64,
) -> Result<(), String> {
    use local_state::SessionRemoval;

    match manual_catalog()
        .and_then(|catalog| catalog.forget_unaccepted_add(handle, source, revision))
        .map_err(|error| error.to_string())?
    {
        SessionRemoval::Removed | SessionRemoval::Stale => Ok(()),
        SessionRemoval::CleanupPending => {
            Err("Couldn’t remove the cancelled sign-in credentials.".into())
        }
    }
}

/// Reauthenticate the exact expired selection after its writer has stopped.
pub(crate) fn prepare_after_deferred_expiry(
    client: Client,
    deferred: &mut DeferredExpiry,
    revision: u64,
    claim: impl FnOnce() -> bool,
) -> Result<Option<PreparedManual>, String> {
    let next_revision = revision
        .checked_add(1)
        .ok_or("Account selection revision exhausted.")?;
    let catalog = manual_catalog().map_err(|error| error.to_string())?;
    if !claim() {
        return Ok(None);
    }
    let saved = SavedSession {
        server: client.server().into(),
        user_id: client.me().id.clone(),
        token: client.token().into(),
        login_session: client.is_login_session(),
    };
    let (handle, uncertain) =
        match catalog.replace_selected_after_reauth(&saved, &deferred.handle, revision) {
            Ok(Some(handle)) => (handle, false),
            Ok(None) => return Ok(None),
            Err(local_state::Error::SessionCommitUncertain { handle }) => (handle, true),
            Err(error) => return Err(error.to_string()),
        };

    // Preserve the exact published generation before any fallible read.
    let replacement = deferred.replacement.insert(DeferredReplacement {
        handle,
        revision: next_revision,
    });
    if uncertain {
        return Err(local_state::Error::SessionCommitUncertain {
            handle: replacement.handle.clone(),
        }
        .to_string());
    }
    let Some(prepared) = replacement.prepare().map_err(|error| error.to_string())? else {
        return Ok(None);
    };
    prepared.verify_manual(client)
}

/// Prepare the binding without selecting it or opening its writer.
/// The caller must already hold the canonical account reservation.
pub(crate) fn prepare_manual_account(
    client: Client,
    expected: Option<&SessionHandle>,
    revision: u64,
    allow_session_only: bool,
    authorize: impl FnOnce() -> bool,
    on_added: impl FnOnce(SessionHandle),
) -> Result<Option<PreparedManual>, String> {
    use super::session_binding::Remember;
    let catalog = manual_catalog().map_err(|error| error.to_string())?;
    let index = catalog.index().map_err(|error| error.to_string())?;
    if index.active.as_ref() != expected || index.active_revision != revision {
        return Ok(None);
    }
    if let Some(handle) = expected {
        let current = catalog
            .load(handle)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "Couldn’t confirm the currently selected account.".to_owned())?;
        // Replacing a selected generation also changes the catalog selection.
        // This path only prepares a different account for a later conditional switch.
        if current.server == client.server() && current.user_id == client.me().id {
            return Err("The selected account must be released before signing in again.".into());
        }
    }
    if !authorize() {
        return Ok(None);
    }
    let saved = SavedSession {
        server: client.server().into(),
        user_id: client.me().id.clone(),
        token: client.token().into(),
        login_session: client.is_login_session(),
    };
    let target = if allow_session_only && expected.is_none() {
        let sessions = open_sessions().map_err(|error| error.to_string())?;
        match sessions
            .remember_verified(&saved, None)
            .map_err(|error| error.to_string())?
        {
            Remember::Remembered(binding) => binding
                .remembered_handle()
                .cloned()
                .ok_or("Couldn’t confirm the saved sign-in.")?,
            Remember::SessionOnly(binding) => {
                let selection = SessionOnlySelection {
                    binding: binding.clone(),
                    revision,
                };
                let account = VerifiedAccount {
                    client,
                    binding,
                    manual_sign_in: true,
                };
                return Ok(Some(PreparedManual::SessionOnly(account, selection)));
            }
            Remember::Uncertain(_) => return Err("Couldn’t confirm the saved sign-in.".into()),
        }
    } else {
        let remembered = match expected {
            Some(active) => match catalog.remember_new_for_switch(&saved, active, revision) {
                Ok(None) => return Ok(None),
                Err(local_state::Error::SessionScopeConflict { .. }) => {
                    return Err("This account is already present.".into());
                }
                result => result,
            },
            None => catalog.remember_manual_login(&saved),
        };
        remembered
            .map_err(|error| error.to_string())?
            .ok_or("Couldn’t save the verified sign-in while another account is present.")?
    };
    if expected.is_some() {
        on_added(target.clone());
    }
    let Some(prepared) =
        AccountSwitch::prepare(&target, expected, revision).map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    prepared.verify_manual(client)
}

#[cfg(test)]
pub(crate) type DeactivateBarrier = (oneshot::Sender<()>, oneshot::Receiver<()>);

#[cfg(test)]
pub(crate) type DraftCheckPause = oneshot::Sender<std::sync::mpsc::Sender<()>>;

/// Allocate fresh ports for each activation. A delayed UI sample can only write
/// to the old ports, which the worker drops when acknowledging deactivation.
#[derive(Clone, Default)]
pub(crate) struct ForegroundPorts {
    pub(crate) slot: ClientSlot,
    pub(crate) navigation: Navigation,
    pub(crate) visibility: Visibility,
    pub(crate) posting_visibility: posting_access::Visibility,
    pub(crate) draft_display: draft_handoff::DraftDisplay,
    #[cfg(test)]
    pub(crate) deactivate_barrier: Arc<std::sync::Mutex<Option<DeactivateBarrier>>>,
    #[cfg(test)]
    pub(crate) draft_check_pause: Arc<std::sync::Mutex<Option<DraftCheckPause>>>,
    pub(crate) notifications: Option<mpsc::Sender<(u64, u64, mm_client::NotificationEvent)>>,
}

pub(crate) enum WorkerCommand<A> {
    Activate(A, ForegroundPorts, oneshot::Sender<bool>),
    Deactivate(A, oneshot::Sender<bool>),
    Foreground(A, Command),
    /// An already accepted result routed to its original WorkerId.
    Accepted(Command),
    CheckDrafts(oneshot::Sender<bool>),
    Stop(ExitMode, oneshot::Sender<bool>),
    ParkExpiredForReauth(Client, oneshot::Sender<bool>),
}

pub(crate) struct DeferredExpiry {
    binding: RuntimeBinding,
    pub(crate) handle: SessionHandle,
    pub(crate) replacement: Option<DeferredReplacement>,
}

pub(crate) struct DeferredReplacement {
    pub(crate) handle: SessionHandle,
    pub(crate) revision: u64,
}

impl DeferredReplacement {
    pub(crate) fn prepare(&self) -> local_state::Result<Option<AccountSwitch>> {
        AccountSwitch::prepare(&self.handle, Some(&self.handle), self.revision)
    }
}

impl DeferredExpiry {
    pub(crate) fn matches(&self, client: &Client) -> bool {
        self.binding
            .matches_identity(client.server(), &client.me().id)
    }
}

pub(crate) enum WorkerEvent<A> {
    Snapshot(A, Arc<Snapshot>),
    SessionEnded(Option<DeferredExpiry>),
}

pub(crate) struct Worker<A> {
    pub(crate) commands: mpsc::UnboundedSender<WorkerCommand<A>>,
    pub(crate) task: JoinHandle<WorkerExit>,
}

pub(crate) struct StartFailure {
    pub(crate) message: String,
    /// Only a joined Stopped outcome proves the reservation can be released.
    pub(crate) exit: Result<WorkerExit, JoinError>,
}

#[must_use = "Keep the original worker reservation while drafts are held"]
pub(crate) enum WorkerExit {
    Stopped(bool),
    DraftsHeld(Box<HeldWorker>),
}

/// Opaque ownership of the original account, writer, and unconfirmed edits.
pub(crate) struct HeldWorker {
    controller: Controller,
    failed_saves: mpsc::UnboundedReceiver<u64>,
    activated_once: bool,
    retained_reauth_generation: Option<SessionHandle>,
    retained_selected_revision: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct OwnerIdentity {
    pub(crate) epoch: u64,
    pub(crate) server: String,
    pub(crate) user: String,
    pub(crate) handle: SessionHandle,
}

pub(crate) enum OwnerRoute {
    Remembered(OwnerIdentity),
    SessionOnly,
}

#[must_use = "Retain the transferred account until adopted or stopped"]
pub(crate) struct TransferredOwner {
    pub(crate) identity: OwnerIdentity,
    pub(crate) worker: Box<HeldWorker>,
}

impl TransferredOwner {
    #[cfg(test)]
    pub(crate) fn pause_drafts_for_test(
        &self,
    ) -> (
        std::sync::mpsc::Sender<()>,
        std::sync::mpsc::Receiver<DraftFence>,
    ) {
        let writer = self.worker.controller.writer.as_ref().unwrap();
        let release = writer.pause();
        (release, writer.request_fence().unwrap())
    }

    pub(super) async fn take(
        mut controller: Controller,
        failed_saves: mpsc::UnboundedReceiver<u64>,
        identity: OwnerIdentity,
    ) -> Self {
        controller.detach_foreground().await;
        controller.managed_runtime = true;
        Self {
            identity,
            worker: Box::new(HeldWorker {
                controller,
                failed_saves,
                activated_once: true,
                retained_reauth_generation: None,
                retained_selected_revision: None,
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn selection_is_current(&self) -> bool {
        self.worker
            .controller
            .session
            .as_ref()
            .is_some_and(|binding| {
                open_sessions()
                    .and_then(|sessions| sessions.remembered_selection_is_current(binding))
                    .unwrap_or(false)
            })
    }
}

impl HeldWorker {
    pub(crate) fn bind_draft_publication(&self, publication: &DraftPublication) {
        if let Some(writer) = &self.controller.writer {
            writer.bind_publication(publication);
        }
        if let Some(writer) = self
            .controller
            .expired_draft_writes
            .as_ref()
            .and_then(|writes| writes.writer.as_ref())
        {
            writer.bind_publication(publication);
        }
    }

    pub(crate) fn prepare_retained_reauth(&mut self, client: &Client) -> bool {
        self.controller.prepare_retained_reauth(client)
    }

    pub(crate) fn confirms_retained_continuity(&self, selected: &SessionHandle) -> bool {
        !self.controller.retained_draft_inputs.is_empty()
            && self.controller.retained_draft_inputs.iter().all(|input| {
                input
                    .continuity
                    .as_ref()
                    .is_some_and(|proof| proof.confirms_handle(selected))
            })
    }

    pub(crate) fn authorize_retained_reauth(&mut self, account: &VerifiedAccount) -> bool {
        let Some(generation) = account.binding.remembered_handle() else {
            return false;
        };
        if !account.manual_sign_in
            || !self.prepare_retained_reauth(&account.client)
            || !self.confirms_retained_continuity(generation)
            || self.controller.retained_draft_inputs.iter().any(|input| {
                input.epoch == self.controller.epoch
                    || input.binding.remembered_handle() == Some(generation)
            })
        {
            return false;
        }
        self.retained_reauth_generation = Some(generation.clone());
        self.retained_selected_revision = None;
        true
    }

    pub(crate) fn can_resume_retained(&self, generation: &SessionHandle) -> bool {
        self.retained_reauth_generation.as_ref() == Some(generation)
    }

    pub(crate) fn can_retry_selected_retained(
        &self,
        selected: &SessionHandle,
        revision: u64,
    ) -> bool {
        self.can_resume_retained(selected)
            || self.retained_reauth_generation.as_ref().is_some_and(|generation| {
                generation.account_key() == selected.account_key()
                    // Removing the selected sign-in and selecting a new one
                    // takes at least two revisions. A single revision can
                    // prove a continuous replacement of the selected account.
                    && self.retained_selected_revision.and_then(|previous| previous.checked_add(1)) == Some(revision)
            })
    }

    pub(crate) fn authorize_selected_retained_retry(
        &mut self,
        account: &mut VerifiedAccount,
        revision: u64,
    ) -> bool {
        let Some(generation) = account.binding.remembered_handle() else {
            return false;
        };
        if !self.can_retry_selected_retained(generation, revision) {
            return false;
        }
        account.manual_sign_in = true;
        if !self.authorize_retained_reauth(account) {
            return false;
        }
        self.retained_selected_revision = Some(revision);
        true
    }

    pub(crate) fn replace_revoked_selected(
        &mut self,
        selected: &SessionHandle,
        revision: u64,
        client: Client,
    ) -> local_state::Result<Option<(VerifiedAccount, VerifiedSwitch)>> {
        if !self.can_resume_retained(selected)
            || !self.prepare_retained_reauth(&client)
            || !self.confirms_retained_continuity(selected)
        {
            return Ok(None);
        }
        let next_revision = revision
            .checked_add(1)
            .ok_or(local_state::Error::InvalidSessionRecord)?;
        let saved = SavedSession {
            server: client.server().into(),
            user_id: client.me().id.clone(),
            token: client.token().into(),
            login_session: client.is_login_session(),
        };
        let replacement =
            match manual_catalog()?.replace_selected_after_reauth(&saved, selected, revision) {
                Ok(Some(handle)) => handle,
                Ok(None) => return Ok(None),
                Err(local_state::Error::SessionCommitUncertain { handle }) => {
                    // Next Login must observe and verify this exact handle before opening storage.
                    self.retained_reauth_generation = Some(handle.clone());
                    self.retained_selected_revision = Some(next_revision);
                    return Err(local_state::Error::SessionCommitUncertain { handle });
                }
                Err(error) => return Err(error),
            };
        // Associate the retained input before any fallible read or writer open.
        self.retained_reauth_generation = Some(replacement.clone());
        self.retained_selected_revision = Some(next_revision);
        let Some(prepared) =
            AccountSwitch::prepare(&replacement, Some(&replacement), next_revision)?
        else {
            return Ok(None);
        };
        prepared.verify(client)
    }

    pub(crate) fn reauthenticate_retained(&mut self, account: VerifiedAccount) -> bool {
        if !account.binding.remembered_handle().is_some_and(|handle| {
            self.can_resume_retained(handle) && self.confirms_retained_continuity(handle)
        }) || !self.prepare_retained_reauth(&account.client)
        {
            return false;
        }
        let Ok(sessions) = open_sessions() else {
            return false;
        };
        self.controller
            .install_authenticated(&sessions, account.client, account.binding, true);
        if self.controller.client.is_none() {
            return false;
        }
        self.activated_once = false;
        true
    }

    pub(crate) fn commit_retained_reauth(&mut self) {
        self.retained_reauth_generation = None;
        self.retained_selected_revision = None;
    }

    pub(crate) async fn confirm_retained_reauth(
        &mut self,
        confirm: impl FnOnce() -> Result<Option<()>, String>,
    ) -> Result<Option<()>, String> {
        let result = confirm();
        if !matches!(result, Ok(Some(()))) && !self.abort_retained_reauth().await {
            return Err("Couldn’t close the unselected account’s draft writer.".into());
        }
        result
    }

    /// An unselected replacement has never accepted an edit or started a feed.
    /// Join its provisional writer, while keeping the retained input private.
    async fn abort_retained_reauth(&mut self) -> bool {
        if self.activated_once
            || self.controller.foreground
            || self
                .controller
                .session
                .as_ref()
                .and_then(RuntimeBinding::remembered_handle)
                != self.retained_reauth_generation.as_ref()
            || self.retained_reauth_generation.is_none()
        {
            return false;
        }
        let saved = self.controller.stop_account(ExitMode::Save).await;
        self.controller.reset();
        saved
    }
}

impl Controller {
    fn prepare_retained_reauth(&mut self, client: &Client) -> bool {
        let controller = self;
        if controller.client.is_some()
            || controller.session.is_some()
            || controller.writer.is_some()
            || !controller.unwritten_edits.is_empty()
        {
            return false;
        }
        let matches = |binding: &RuntimeBinding| {
            binding.remembered_handle().is_some()
                && binding.matches_identity(client.server(), &client.me().id)
        };
        if controller
            .expired_draft_writes
            .as_ref()
            .is_some_and(|writes| {
                writes
                    .binding
                    .as_ref()
                    .is_none_or(|binding| !matches(binding))
            })
            || controller
                .retained_draft_inputs
                .iter()
                .any(|input| !matches(&input.binding))
        {
            return false;
        }
        controller.ready_for_authentication() && !controller.retained_draft_inputs.is_empty()
    }
}

impl HeldWorker {
    pub(crate) async fn finish(mut self: Box<Self>, mode: ExitMode) -> WorkerExit {
        self.controller.detach_foreground().await;
        if mode == ExitMode::Save && !self.controller.managed_drafts_ready() {
            return WorkerExit::DraftsHeld(self);
        }
        WorkerExit::Stopped(self.controller.stop_account(mode).await)
    }

    #[cfg(test)]
    pub(crate) fn resume<A: Clone + Eq + Send + 'static>(
        self: Box<Self>,
        is_foreground: impl Fn(&A) -> bool + Send + 'static,
        publish: impl FnMut(WorkerEvent<A>) + Send + 'static,
    ) -> Worker<A> {
        self.resume_managed(DraftPublication::default(), is_foreground, publish)
    }

    /// Resume the same worker and reservation with a fresh command channel.
    pub(crate) fn resume_managed<A: Clone + Eq + Send + 'static>(
        self: Box<Self>,
        publication: DraftPublication,
        is_foreground: impl Fn(&A) -> bool + Send + 'static,
        publish: impl FnMut(WorkerEvent<A>) + Send + 'static,
    ) -> Worker<A> {
        self.bind_draft_publication(&publication);
        let (commands, requests) = mpsc::unbounded_channel();
        let task = spawn_account_worker(publication.scope(run_worker(
            self,
            requests,
            is_foreground,
            publish,
        )));
        Worker { commands, task }
    }
}

/// Launch after reserving the account. Register the handle only after startup
/// has opened that exact generation. The callback belongs to the reserved ID.
pub(crate) async fn start<A: Clone + Eq + Send + 'static>(
    account: VerifiedAccount,
    publication: DraftPublication,
    is_foreground: impl Fn(&A) -> bool + Send + 'static,
    publish: impl FnMut(WorkerEvent<A>) + Send + 'static,
) -> Result<Worker<A>, StartFailure> {
    let (commands, requests) = mpsc::unbounded_channel();
    let (started, ready) = oneshot::channel();
    let task = spawn_account_worker(publication.scope(async move {
        let (io_errors, failed_saves) = mpsc::unbounded_channel();
        let mut controller = Controller {
            io_errors,
            foreground: false,
            managed_runtime: true,
            ..Controller::default()
        };
        let Ok(sessions) = open_sessions() else {
            let _ = started.send(Err("Couldn’t open local sign-in storage.".to_owned()));
            return WorkerExit::Stopped(false);
        };
        if account.binding.remembered_handle().is_none() {
            controller.storage_error =
                "Signed in for this session. The sign-in could not be saved.".into();
        }
        // A saved account switch is distinct from an explicit reauthentication.
        controller.install_authenticated(
            &sessions,
            account.client,
            account.binding,
            account.manual_sign_in,
        );
        if controller.client.is_none() {
            let _ = started.send(Err(controller.error));
            return WorkerExit::Stopped(false);
        }
        let _ = started.send(Ok(()));
        let state = Box::new(HeldWorker {
            controller,
            failed_saves,
            activated_once: false,
            retained_reauth_generation: None,
            retained_selected_revision: None,
        });
        run_worker(state, requests, is_foreground, publish).await
    }));
    await_start(commands, ready, task).await
}

async fn await_start<A>(
    commands: mpsc::UnboundedSender<WorkerCommand<A>>,
    ready: oneshot::Receiver<Result<(), String>>,
    task: JoinHandle<WorkerExit>,
) -> Result<Worker<A>, StartFailure> {
    match ready.await {
        Ok(Ok(())) => Ok(Worker { commands, task }),
        result => {
            // Close the command stream before joining a failed startup.
            drop(commands);
            let exit = task.await;
            let message = result
                .ok()
                .and_then(Result::err)
                .unwrap_or_else(|| "Couldn’t start the account controller.".into());
            Err(StartFailure { message, exit })
        }
    }
}

async fn run_worker<A: Clone + Eq>(
    mut state: Box<HeldWorker>,
    mut requests: mpsc::UnboundedReceiver<WorkerCommand<A>>,
    is_foreground: impl Fn(&A) -> bool,
    mut publish: impl FnMut(WorkerEvent<A>),
) -> WorkerExit {
    let mut active = None;
    #[cfg(test)]
    let mut deactivate_barrier = None;
    #[cfg(test)]
    let mut draft_check_pause = None;
    let mut last = None;
    let mut timer = interval(Duration::from_secs(1));
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        let controller = &mut state.controller;
        let was_signed_in = controller.client.is_some();
        let changed = tokio::select! {
            request = requests.recv() => match request {
                Some(WorkerCommand::Activate(activation, ports, reply)) => {
                    let accepted = active.is_none()
                        && controller.client.is_some()
                        && is_foreground(&activation);
                    if accepted {
                        #[cfg(test)]
                        {
                            deactivate_barrier = ports.deactivate_barrier.lock().unwrap().take();
                            draft_check_pause = Some(ports.draft_check_pause.clone());
                        }
                        controller.attach_foreground(ports);
                            if !state.activated_once {
                                controller.start_account_feed();
                            }
                        active = Some(activation);
                        state.activated_once = true;
                        last = None;
                    }
                    let _ = reply.send(accepted);
                    accepted
                }
                Some(WorkerCommand::Deactivate(activation, reply)) => {
                    let accepted = active.as_ref() == Some(&activation);
                    if accepted {
                        active = None;
                        last = None;
                        controller.detach_foreground().await;
                        #[cfg(test)]
                        if let Some((arrived, release)) = deactivate_barrier.take() {
                            let _ = arrived.send(());
                            let _ = release.await;
                        }
                    }
                    let _ = reply.send(accepted);
                    false
                }
                Some(WorkerCommand::Foreground(activation, command))
                    // The dispatcher gates enqueueing. Deactivate is the
                    // FIFO boundary for edits already queued to this visit.
                    if active.as_ref() == Some(&activation)
                        && (matches!(&command, Command::Edit(..)) || is_foreground(&activation)) =>
                {
                    controller.foreground_command(command).await;
                    true
                }
                Some(WorkerCommand::Accepted(command)) if state.activated_once => {
                    if matches!(&command,
                        Command::PostChanged(..) | Command::MissingMembership { .. }
                            | Command::ReactionEmojiUsed(..))
                    {
                        controller.command(command);
                    }
                    true
                }
                Some(WorkerCommand::CheckDrafts(reply)) => {
                    let saved = controller.managed_drafts_ready();
                    #[cfg(test)]
                    if saved
                        && let Some(pause) = draft_check_pause
                            .as_ref()
                            .and_then(|pause| pause.lock().unwrap().take())
                    {
                        // Queue the pause after the successful fence and before Stop can be sent.
                        let _ = pause.send(controller.writer.as_ref().unwrap().pause());
                    }
                    let _ = reply.send(saved);
                    true
                }
                Some(WorkerCommand::Stop(mode, reply)) => {
                    if mode == ExitMode::Save && !controller.managed_drafts_ready() {
                        let _ = reply.send(false);
                        true
                    } else {
                        let saved = controller.stop_account(mode).await;
                        // The reply distinguishes refusal from completion.
                        // The joined exit carries the final save result.
                        let _ = reply.send(true);
                        return WorkerExit::Stopped(saved);
                    }
                }
                Some(WorkerCommand::ParkExpiredForReauth(client, reply)) => {
                    // The dispatcher joins the old actor before reusing its owner.
                    let parked = controller.prepare_retained_reauth(&client);
                    if parked {
                        controller.detach_foreground().await;
                        let _ = reply.send(true);
                        return WorkerExit::DraftsHeld(state);
                    }
                    let _ = reply.send(false);
                    false
                }
                Some(WorkerCommand::Foreground(..) | WorkerCommand::Accepted(_)) => false,
                None => break,
            },
            // Before the first activation the worker only owns local storage.
            changed = controller.advance(&mut state.failed_saves, &mut timer), if state.activated_once => changed,
        };
        if was_signed_in && controller.client.is_none() {
            let deferred = match controller.retirement.as_ref() {
                Some(super::SessionRetirement::Expired(binding)) => {
                    binding.remembered_handle().map(|handle| DeferredExpiry {
                        binding: binding.clone(),
                        handle: handle.clone(),
                        replacement: None,
                    })
                }
                _ => None,
            };
            publish(WorkerEvent::SessionEnded(deferred));
        }
        if changed {
            if active.as_ref().is_some_and(&is_foreground) {
                controller.resume_foreground_navigation();
            }
            controller.reconcile_presentation();
            if let Some(activation) = active
                .as_ref()
                .filter(|activation| is_foreground(activation))
            {
                let view = controller.foreground_snapshot();
                if last.as_deref() != Some(&view) {
                    let view = Arc::new(view);
                    publish(WorkerEvent::Snapshot(activation.clone(), view.clone()));
                    last = Some(view);
                }
            }
        }
    }
    state.finish(ExitMode::Save).await
}

impl Controller {
    pub(super) fn describe_owner(&self, epoch: u64) -> Option<OwnerRoute> {
        if self.managed_runtime
            || !self.current(epoch)
            || self.auth_busy
            || self.logout.is_some()
            || self.retirement.is_some()
        {
            return None;
        }
        let client = self.client.as_ref()?;
        let binding = self.session.as_ref()?;
        if !binding.matches_identity(client.server(), &client.me().id) {
            return None;
        }
        let Some(handle) = binding.remembered_handle() else {
            return Some(OwnerRoute::SessionOnly);
        };
        self.writer.as_ref()?;
        Some(OwnerRoute::Remembered(OwnerIdentity {
            epoch,
            server: client.server().into(),
            user: client.me().id.clone(),
            handle: handle.clone(),
        }))
    }

    fn managed_drafts_ready(&mut self) -> bool {
        let ready = self.drafts_ready_for_exit_with(|writer| {
            let deadline = Instant::now() + Duration::from_millis(100);
            let reply = writer.request_fence_until(deadline).map(|fence| {
                fence.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            });
            #[cfg(test)]
            match &reply {
                Some(Ok(DraftFence::Saved)) => {}
                Some(Ok(DraftFence::Retry)) => eprintln!("Draft fence: writer requested retry"),
                Some(Ok(DraftFence::AccountErased(_))) => {
                    eprintln!("Draft fence: writer account erased");
                }
                Some(Err(error)) => eprintln!("Draft fence: writer reply failed: {error}"),
                None => eprintln!("Draft fence: writer command channel closed"),
            }
            matches!(reply, Some(Ok(DraftFence::Saved)))
        });
        #[cfg(test)]
        if !ready {
            eprintln!(
                "Draft fence: controller refused (retained_input={}, unwritten_edit={})",
                !self.retained_draft_inputs.is_empty(),
                !self.unwritten_edits.is_empty()
            );
        }
        ready
    }

    fn attach_foreground(&mut self, ports: ForegroundPorts) {
        self.reconnect_pending = false;
        self.reconnect_editor = None;
        self.slot = ports.slot;
        self.navigation = ports.navigation;
        self.visibility = ports.visibility;
        self.posting_visibility = ports.posting_visibility;
        self.draft_display = ports.draft_display;
        self.notification_events = ports.notifications;
        // Existing navigation jobs keep their original intent across visits.
        let next_intent = self
            .intent
            .checked_add(1)
            .expect("navigation intents exhausted");
        self.navigation.fetch_max(next_intent, Ordering::AcqRel);
        self.intent = self.navigation.load(Ordering::Acquire);
        self.foreground = true;
        self.awaiting_foreground_directory = true;
        self.backfill_view();
        self.invalidate_directory();
        self.refresh_directory();
    }

    async fn detach_foreground(&mut self) {
        self.reconnect_pending = false;
        self.reconnect_editor = None;
        self.foreground = false;
        self.foreground_navigation = None;
        self.receipt_generation = self.receipt_generation.wrapping_add(1);
        if let Some(job) = self.receipt_job.take() {
            job.abort();
        }
        self.mark_read = None;
        self.read_order = ReadOrder::default();
        self.backfill_view();
        self.history.cancel();
        if let Some(job) = self.open_job.take() {
            job.abort();
        }
        self.history_read = None;
        self.sidebar_target = None;
        self.posting_access.invalidate();
        self.membership_revision = self.membership_revision.wrapping_add(1);
        self.reconcile_retained_drafts();
        self.close_draft_panel();
        self.forward.close();
        *self.slot.lock().unwrap() = None;
        *self.visibility.lock().unwrap() = None;
        self.posting_visibility.clear();
        self.slot = Default::default();
        self.navigation = Default::default();
        self.visibility = Default::default();
        self.posting_visibility = Default::default();
        self.draft_display = Default::default();
        self.notification_events = None;
        if let Some(drained) = self.receipt_drained.take() {
            let _ = drained.await;
        }
    }

    pub(super) fn foreground_ready(&self) -> bool {
        self.foreground
            && !self.awaiting_foreground_directory
            && (self.workspace.selection.room.is_none()
                || self.view_ready.as_ref() == Some(&self.workspace.selection))
    }

    fn foreground_snapshot(&self) -> Snapshot {
        if self.client.is_none() || self.foreground_ready() {
            *self.slot.lock().unwrap() = self.client.clone().map(|client| (client, self.epoch));
            return self.snapshot();
        }
        *self.slot.lock().unwrap() = None;
        *self.visibility.lock().unwrap() = None;
        let local_editor = self
            .reconnect_editor
            .as_ref()
            .and_then(|(intent, selection)| {
                if !self.foreground
                    || *intent != self.intent
                    || !super::navigation_is_current(&self.navigation, *intent)
                    || selection != &self.workspace.selection
                    || self.writer.is_none()
                {
                    return None;
                }
                let key = selection.destination(selection.root.is_some())?;
                if self.denied.contains_key(&key.room) {
                    return None;
                }
                let draft = self.workspace.drafts.entries.get(&key)?.clone();
                Some((key, draft))
            });
        Snapshot {
            workspace_withheld: self.reconnect_pending,
            local_editor,
            signed_in: true,
            // Rechecking a conversation must not block opening Accounts.
            busy: !self.reconnect_pending
                && (self.directory_job.is_some() || self.view_job.is_some()),
            epoch: self.epoch,
            intent: self.intent,
            membership_revision: self.membership_revision,
            status: self.status.clone(),
            error: if self.reconnect_pending {
                [&self.read_error, &self.storage_error]
                    .into_iter()
                    .filter(|message| !message.is_empty())
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                self.read_error.clone()
            },
            ..Snapshot::default()
        }
    }

    fn resume_foreground_navigation(&mut self) {
        let Some(pending) = &self.foreground_navigation else {
            return;
        };
        if !self.current(pending.epoch)
            || self.navigation.load(Ordering::Acquire) != pending.intent
            || pending.original_source_room.as_ref().is_some_and(|room| {
                self.workspace.selection.room.as_ref() != Some(room)
                    || self.denied.contains_key(room)
            })
        {
            self.foreground_navigation = None;
        } else if self.foreground_ready() {
            let pending = self.foreground_navigation.take().unwrap();
            self.command(pending.command);
        }
    }

    async fn foreground_command(&mut self, command: Command) {
        match command {
            Command::Resume
            | Command::Login { .. }
            | Command::Verify(..)
            | Command::CancelVerification(..)
            | Command::CheckDrafts(_)
            | Command::Shutdown(_) => {}
            Command::SignOut(epoch) if self.current(epoch) => {
                // Retain the join, even for an explicit discard of unwritten data.
                let writer = self.writer.take();
                self.sign_out();
                join_writer(writer, ExitMode::DiscardUnwritten).await;
            }
            Command::Refresh(epoch) if self.current(epoch) => self.command(Command::Refresh(epoch)),
            Command::Edit(epoch, key, draft) if self.reconnect_pending => {
                if self.current(epoch) && self.workspace.drafts.entries.contains_key(&key) {
                    self.edit_local_draft(&key, draft);
                }
            }
            Command::Edit(..) | Command::CancelPendingNavigation { .. } => self.command(command),
            _ if self.foreground_ready() => self.command(command),
            Command::SelectRoom(epoch, intent, ..)
            | Command::SelectTeam(epoch, intent, ..)
            | Command::OpenThread(epoch, intent, ..)
            | Command::CloseThread(epoch, intent, ..)
            | Command::OpenOriginal(epoch, intent, ..)
            | Command::OpenFollowedThread { epoch, intent, .. } => {
                // Keep the latest request, but let the current channel's
                // refresh finish before using its directory or posts.
                // Cancellation can apply a held backfill and revoke the
                // source before the deferred OpenOriginal is installed.
                let original_source_room = match &command {
                    Command::OpenOriginal(..) => self.workspace.selection.room.clone(),
                    Command::OpenFollowedThread { source, .. } => source.room.clone(),
                    _ => None,
                };
                if self.cancel_pending_navigation(epoch, intent) && self.current(epoch) {
                    self.foreground_navigation = Some(ForegroundNavigation {
                        epoch,
                        intent,
                        command,
                        original_source_room,
                    });
                    self.resume_foreground_navigation();
                }
            }
            _ => {}
        }
    }

    async fn stop_account(&mut self, mode: ExitMode) -> bool {
        if self.foreground || self.receipt_drained.is_some() {
            self.detach_foreground().await;
        }
        self.stop_jobs_for_exit().await;
        let saved = join_writer(self.writer.take(), mode).await;
        let retired = if let Some(mut writes) = self.expired_draft_writes.take() {
            let writer_saved = join_writer(writes.writer.take(), mode).await;
            writer_saved && writes.finish(mode)
        } else {
            true
        };
        self.await_logout_for_exit().await;
        saved && retired
    }
}

async fn join_writer(writer: Option<DraftWriter>, mode: ExitMode) -> bool {
    let Some(writer) = writer else { return true };
    tokio::task::spawn_blocking(move || writer.finish(mode))
        .await
        .unwrap_or(false)
}

#[cfg(test)]
mod reconnect_navigation_test;

#[cfg(test)]
mod reconnect_after_return_test;

#[cfg(test)]
#[path = "send_tests/reconnect_editor.rs"]
mod reconnect_editor;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::{
        Job, VisibleRoom, send_tests::request_with_headers, tests::history_post,
    };
    use crate::workspace::{Destination, Draft};
    use local_state::{LocalState, PendingSend};
    use mm_client::Post;
    use std::{fs, sync::atomic::AtomicU64};
    use tokio::{
        io::AsyncWriteExt,
        net::TcpListener,
        time::{Instant, timeout},
    };

    fn post(id: &str, attempt: &str) -> Post {
        let mut post = history_post(id, 1, "room");
        post.user_id = "viewer".into();
        post.pending_id = attempt.into();
        post
    }

    async fn loopback_client() -> (TcpListener, Client) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        let authenticate = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (headers, _) = request_with_headers(&mut stream).await;
            assert!(headers.starts_with("GET /api/v4/users/me "));
            let body = br#"{"id":"viewer","username":"fixture"}"#;
            stream.write_all(format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len(),
            ).as_bytes()).await.unwrap();
            stream.write_all(body).await.unwrap();
        };
        let (client, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(Client::resume(&server, "fixture"), authenticate)
        })
        .await
        .unwrap();
        (listener, client.unwrap())
    }

    #[tokio::test]
    async fn add_during_reconnect_retires_navigation_without_losing_the_inflight_refresh() {
        for refresh_first in [false, true] {
            timeout(
                Duration::from_secs(8),
                exercise_add_during_reconnect(refresh_first),
            )
            .await
            .unwrap();
        }
    }

    async fn exercise_add_during_reconnect(refresh_first: bool) {
        use crate::controller::{
            cancel_navigation_test::{accept_original, answer_original, reply_json},
            send_tests::logout_fixture,
        };
        use mm_client::LiveEvent;
        use serde_json::json;

        const ROOM: &str = "source";
        let (server, client) = logout_fixture(false).await;
        let (origin, user) = (client.server().to_owned(), client.me().id.clone());
        let profile = tempfile::tempdir().unwrap();
        let open = || LocalState::open_at(profile.path(), &origin, &user).unwrap();
        let mut store = open();
        store.set_draft(ROOM, None, "previous text").unwrap();
        let writer = DraftWriter::start(open(), || {}).unwrap();
        let mut controller = Controller {
            client: Some(client),
            store: Some(store),
            writer: Some(writer),
            managed_runtime: true,
            live_online: true,
            connected: true,
            ..Controller::default()
        };
        controller.workspace.selection.team = "alpha".into();
        controller.workspace.select_room(Some(ROOM.into()));
        controller.workspace.known_rooms.insert(ROOM.into());
        controller.workspace.posts = vec![history_post("cached", 1, ROOM)];
        let source = controller.workspace.selection.clone();
        let destination = source.destination(false).unwrap();
        controller.view_ready = Some(source.clone());
        controller.ensure_editors();
        let visible = controller.foreground_snapshot();
        assert_eq!(visible.draft.text, "previous text");
        assert!(
            controller
                .draft_display
                .render(&visible, &Default::default())
        );

        // Complete the HTTP read for an older navigation and hold its job
        // result until after reconnect and the first Add click.
        controller.navigation.store(1, Ordering::Release);
        controller
            .foreground_command(Command::OpenOriginal(0, 1, "target-post".into(), false))
            .await;
        let original = accept_original(&server).await;
        answer_original(&server, original, &user, true).await;
        let late = controller.jobs.join_next().await.unwrap().unwrap();
        assert!(matches!(&late, Job::Original(_, Ok(_))));

        controller.live_event(Some(LiveEvent::Disconnected));
        assert!(!controller.foreground_ready());
        controller.refresh_view();
        let refresh_revision = controller.view_revision;
        let (mut refresh, _) = server.accept().await.unwrap();
        let (headers, _) = request_with_headers(&mut refresh).await;
        assert!(headers.starts_with("GET /chat/api/v4/channels/source/posts?"));

        let draft = Draft {
            text: "last input before Add".into(),
            edit: 1,
        };
        controller
            .foreground_command(Command::Edit(0, destination.clone(), draft.clone()))
            .await;
        controller.navigation.store(2, Ordering::Release);
        let mut refresh = Some(refresh);
        let mut finish_refresh = async |controller: &mut Controller| {
            reply_json(
                refresh.take().unwrap(),
                json!({
                    "order": ["backfilled"],
                    "posts": {"backfilled": {
                        "id": "backfilled", "channel_id": ROOM, "user_id": user,
                        "message": "refreshed history", "create_at": 2
                    }}
                }),
            )
            .await;
            let (mut membership, _) = server.accept().await.unwrap();
            let (headers, _) = request_with_headers(&mut membership).await;
            assert!(
                headers.starts_with(&format!("GET /chat/api/v4/channels/source/members/{user} "))
            );
            reply_json(membership, json!({"channel_id": ROOM, "user_id": user})).await;
            let job = controller.jobs.join_next().await.unwrap().unwrap();
            assert!(matches!(&job, Job::View { posts: Ok(_), .. }));
            job
        };
        if refresh_first {
            let job = finish_refresh(&mut controller).await;
            controller.complete(job);
            assert!(!controller.foreground_ready());
        }

        let (reply, confirmation) = oneshot::channel();
        controller
            .foreground_command(Command::CancelPendingNavigation {
                epoch: 0,
                intent: 2,
                reply,
            })
            .await;
        let confirmed = confirmation.await.unwrap();
        assert_eq!(confirmed.is_some(), refresh_first);
        let visible = controller.foreground_snapshot();
        assert_eq!(visible.intent, 2);
        if !refresh_first {
            assert!(
                visible.selection.room.is_none(),
                "Add must wait for a ready view"
            );
        }

        controller.complete(late);
        assert_eq!(controller.workspace.selection, source);
        assert!(controller.open_job.is_none());
        assert!(controller.active_context.is_none());

        if !refresh_first {
            let job = finish_refresh(&mut controller).await;
            controller.complete(job);
        }
        assert!(controller.foreground_ready());
        assert_eq!(controller.view_revision, refresh_revision);
        let visible = controller.foreground_snapshot();
        assert_eq!(visible.intent, 2);
        assert_eq!(visible.selection, source);
        assert_eq!(visible.posts[0].id, "backfilled");
        assert_eq!(visible.draft, draft);

        controller.navigation.store(3, Ordering::Release);
        let (reply, accepted) = oneshot::channel();
        controller
            .foreground_command(Command::CancelPendingNavigation {
                epoch: 0,
                intent: 3,
                reply,
            })
            .await;
        let settled = accepted.await.unwrap().unwrap();
        assert_eq!(settled.intent, 3);
        assert_eq!(settled.selection, source);
        assert_eq!(settled.posts[0].id, "backfilled");
        assert_eq!(settled.draft, draft);
        assert!(controller.stop_account(ExitMode::Save).await);
        assert_eq!(open().try_draft(ROOM, None).unwrap(), draft.text);
    }

    fn held(mut controller: Controller) -> Box<HeldWorker> {
        let (io_errors, failed_saves) = mpsc::unbounded_channel();
        controller.io_errors = io_errors;
        Box::new(HeldWorker {
            controller,
            failed_saves,
            activated_once: false,
            retained_reauth_generation: None,
            retained_selected_revision: None,
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn one_check_drafts_saves_after_a_brief_shared_lock_conflict() {
        let profile = tempfile::tempdir().unwrap();
        let open =
            || LocalState::open_at(profile.path(), "https://a.example.invalid", "viewer").unwrap();
        let mut disk = open();
        let mut other =
            LocalState::open_at(profile.path(), "https://b.example.invalid", "viewer").unwrap();
        other
            .set_draft("room", None, "B's independent input")
            .unwrap();
        disk.set_draft("room", None, "submitted").unwrap();
        let submitted = PendingSend {
            pending_id: "pending".into(),
            channel_id: "room".into(),
            root_id: None,
            body: "submitted".into(),
            file_ids: vec![],
        };
        disk.record_send(&submitted).unwrap();
        let writer = DraftWriter::start(open(), || {}).unwrap();
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(profile.path().join("drafts-v1/.updates.lock"))
            .unwrap();
        lock.lock().unwrap();
        let (first_busy, observed_busy) = oneshot::channel();
        let trace = writer.on_fence_contention(move || {
            drop(lock);
            first_busy.send(()).unwrap();
        });
        let channel = destination();
        let thread = Destination {
            root: Some("thread".into()),
            ..channel.clone()
        };
        assert!(writer.edit(channel, edit("A's newer channel input", 1)));
        assert!(writer.edit(thread, edit("A's newer reply input", 2)));
        let controller = Controller {
            foreground: false,
            managed_runtime: true,
            store: Some(disk),
            writer: Some(writer),
            ..Controller::default()
        };
        let Worker { commands, task } = held(controller).resume(|_: &u64| false, |_| {});
        let (reply, result) = oneshot::channel();
        assert!(commands.send(WorkerCommand::CheckDrafts(reply)).is_ok());
        assert!(
            matches!(
                timeout(Duration::from_secs(5), observed_busy).await,
                Ok(Ok(()))
            ),
            "writer did not observe lock contention, fence time in µs relative to deadline: {:?}",
            trace.timing()
        );
        assert!(
            timeout(Duration::from_secs(5), result)
                .await
                .unwrap()
                .unwrap(),
            "CheckDrafts did not save, fence time in µs relative to deadline: {:?}",
            trace.timing()
        );
        assert_eq!(
            open().try_draft("room", None).unwrap(),
            "A's newer channel input"
        );
        assert_eq!(
            open().try_draft("room", Some("thread")).unwrap(),
            "A's newer reply input"
        );
        assert_eq!(open().pending_sends().unwrap(), [submitted]);
        assert_eq!(
            other.try_draft("room", None).unwrap(),
            "B's independent input"
        );
        drop(commands);
        assert!(matches!(
            timeout(Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap(),
            WorkerExit::Stopped(true)
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn check_drafts_retries_unwritten_edit_after_account_lock_releases() {
        recover_unwritten_edit_after_lock_contention(ExitMode::Save, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn check_drafts_can_discard_unwritten_edit_while_account_lock_is_held() {
        recover_unwritten_edit_after_lock_contention(ExitMode::DiscardUnwritten, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn expired_unwritten_edit_can_retry_or_discard_when_the_account_lock_is_held() {
        recover_unwritten_edit_after_lock_contention(ExitMode::Save, true).await;
        recover_unwritten_edit_after_lock_contention(ExitMode::DiscardUnwritten, true).await;
    }

    async fn recover_unwritten_edit_after_lock_contention(mode: ExitMode, expire: bool) {
        const OLD: &str = "previous draft on disk";
        const LAST: &str = "last unwritten edit";
        let profile = tempfile::tempdir().unwrap();
        let open =
            || LocalState::open_at(profile.path(), "https://example.invalid", "viewer").unwrap();
        let mut disk = open();
        disk.set_draft("room", None, OLD).unwrap();
        let mut controller = Controller {
            foreground: false,
            managed_runtime: true,
            store: Some(open()),
            ..Controller::default()
        };
        let key = destination();
        assert!(controller.workspace.drafts.edit(&key, edit(LAST, 1)));
        controller.unwritten_edits.insert(key, OLD.into());
        if expire {
            controller.expired();
            assert!(controller.expired_draft_writes.is_some());
            assert!(controller.unwritten_edits.is_empty());
        }

        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(profile.path().join("drafts-v1/.updates.lock"))
            .unwrap();
        lock.lock().unwrap();
        let Worker { commands, task } = held(controller).resume(|_: &u64| false, |_| {});
        let (reply, result) = oneshot::channel();
        assert!(commands.send(WorkerCommand::CheckDrafts(reply)).is_ok());
        assert!(
            !timeout(Duration::from_secs(5), result)
                .await
                .expect("CheckDrafts waited for the held lock")
                .unwrap()
        );

        if mode == ExitMode::Save {
            lock.unlock().unwrap();
            assert_eq!(disk.try_draft("room", None).unwrap(), OLD);
        }
        let (reply, result) = oneshot::channel();
        assert!(commands.send(WorkerCommand::Stop(mode, reply)).is_ok());
        assert!(
            timeout(Duration::from_secs(5), result)
                .await
                .unwrap()
                .unwrap()
        );
        assert!(matches!(
            timeout(Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap(),
            WorkerExit::Stopped(true)
        ));
        // Discard must finish before release, leaving no actor to write later.
        drop(lock);
        let expected = if mode == ExitMode::Save { LAST } else { OLD };
        assert_eq!(disk.try_draft("room", None).unwrap(), expected);
    }

    #[tokio::test]
    async fn stale_owner_adoption_reports_refusal_and_retains_the_original_writer() {
        use crate::account_dispatch::{self, OwnerAdoptionError};
        use crate::controller::{
            send_tests::credentials::{FakeCatalog, SharedProfile},
            session_binding::Catalog,
        };

        let (_server, client) = loopback_client().await;
        let saved = SavedSession {
            server: client.server().into(),
            user_id: client.me().id.clone(),
            token: client.token().into(),
            login_session: client.is_login_session(),
        };
        let handle = |digit: &str| {
            serde_json::from_value::<SessionHandle>(serde_json::json!({
                "account": digit.repeat(64), "generation": "1".repeat(64),
            }))
            .unwrap()
        };
        let (a, b) = (handle("a"), handle("b"));
        let profile = SharedProfile::new(vec![
            (
                a.clone(),
                SavedSession {
                    server: saved.server.clone(),
                    user_id: saved.user_id.clone(),
                    token: saved.token.clone(),
                    login_session: saved.login_session,
                },
            ),
            (
                b.clone(),
                SavedSession {
                    server: saved.server.clone(),
                    user_id: "neighbor".into(),
                    token: "neighbor-fixture".into(),
                    login_session: false,
                },
            ),
        ]);
        timeout(Duration::from_secs(8), profile.scope(async {
            assert!(FakeCatalog.set_active(&a).unwrap());
            let revision = FakeCatalog.index().unwrap().active_revision;
            let (verified, _) = AccountSwitch::prepare(&a, Some(&a), revision).unwrap().unwrap()
                .verify(client).unwrap().unwrap();
            let open = || FakeCatalog.open_local_state(&a, &saved.server, &saved.user_id).unwrap().unwrap();
            open().set_draft("room", None, "old text").unwrap();
            let writer = DraftWriter::start(open(), || {}).unwrap();
            let pause = writer.pause();
            assert!(writer.edit(destination(), edit("last input from A", 2)));
            let identity = OwnerIdentity { epoch: 5, server: saved.server.clone(), user: saved.user_id.clone(), handle: a.clone() };
            let owner = TransferredOwner {
                identity: identity.clone(),
                worker: held(Controller { session: Some(verified.binding), writer: Some(writer), store: Some(open()), foreground: false, ..Controller::default() }),
            };
            let (dispatch, _events, task) = account_dispatch::spawn(
                |_, _, _| async { panic!("a transferred owner must not start another worker") },
                |_| ForegroundPorts::default(),
            );
            let mut reservation = dispatch.reserve_owner(identity.clone()).await.unwrap();
            reservation.mark_transfer_requested();
            let adoption = reservation.adopt(Box::new(owner));
            tokio::pin!(adoption);
            // On this current-thread test runtime, queue the adoption without
            // yielding to the dispatcher. Then change the catalog selection.
            tokio::select! {
                biased;
                _ = &mut adoption => panic!("adoption completed before the dispatcher could confirm it"),
                () = std::future::ready(()) => {},
            }
            assert!(FakeCatalog.set_active(&b).unwrap());
            assert!(matches!(adoption.await, Err(OwnerAdoptionError::Rejected(_))));
            assert!(dispatch.reserve_owner(identity).await.is_none());
            assert!(!dispatch.check_drafts().await);
            assert_eq!(open().try_draft("room", None).unwrap(), "old text");
            pause.send(()).unwrap();
            assert!(dispatch.stop(ExitMode::Save).await);
            assert!(task.await.unwrap().is_none());
            assert_eq!(FakeCatalog.index().unwrap().active.as_ref(), Some(&b));
            assert_eq!(open().try_draft("room", None).unwrap(), "last input from A");
        })).await.unwrap();
    }

    #[tokio::test]
    async fn failed_start_transfers_the_original_writer_to_its_caller() {
        let profile = tempfile::tempdir().unwrap();
        let open =
            || LocalState::open_at(profile.path(), "https://fixture.invalid", "viewer").unwrap();
        let writer = DraftWriter::start(open(), || {}).unwrap();
        let owner = held(Controller {
            foreground: false,
            writer: Some(writer),
            store: Some(open()),
            ..Controller::default()
        });
        let (commands, mut input) = mpsc::unbounded_channel();
        let (started, ready) = oneshot::channel();
        let task = tokio::spawn(async move {
            started.send(Err("Startup refused".into())).unwrap();
            assert!(input.recv().await.is_none());
            WorkerExit::DraftsHeld(owner)
        });

        let failure = timeout(
            Duration::from_secs(5),
            await_start::<u64>(commands, ready, task),
        )
        .await
        .unwrap()
        .err()
        .unwrap();
        assert_eq!(failure.message, "Startup refused");
        let WorkerExit::DraftsHeld(owner) = failure.exit.unwrap() else {
            panic!("startup dropped the owner");
        };
        assert!(owner.controller.writer.is_some());
        assert!(matches!(
            owner.finish(ExitMode::Save).await,
            WorkerExit::Stopped(true)
        ));
    }

    fn destination() -> Destination {
        Destination {
            room: "room".into(),
            root: None,
        }
    }

    fn edit(text: &str, edit: u64) -> Draft {
        Draft {
            text: text.into(),
            edit,
        }
    }

    #[tokio::test]
    async fn queued_edit_survives_revocation_until_deactivate_ack_only() {
        let (_listener, client) = loopback_client().await;
        let server = client.server().to_owned();
        let profile = tempfile::tempdir().unwrap();
        let open = || LocalState::open_at(profile.path(), &server, "viewer").unwrap();
        let mut disk = open();
        disk.set_draft("room", None, "old saved draft").unwrap();
        let writer = DraftWriter::start(open(), || {}).unwrap();
        let mut controller = Controller {
            client: Some(client),
            store: Some(open()),
            writer: Some(writer),
            foreground: false,
            managed_runtime: true,
            epoch: 5,
            ..Controller::default()
        };
        controller.workspace.known_rooms.insert("room".into());
        controller.workspace.selection.room(Some("room".into()));
        let authority = Arc::new(AtomicU64::new(1));
        let check = Arc::clone(&authority);
        let Worker { commands, task } = held(controller).resume(
            move |activation: &u64| *activation == check.load(Ordering::Acquire),
            |_| {},
        );
        let (reply, result) = oneshot::channel();
        assert!(
            commands
                .send(WorkerCommand::Activate(
                    1,
                    ForegroundPorts::default(),
                    reply
                ))
                .is_ok()
        );
        assert!(
            timeout(Duration::from_secs(5), result)
                .await
                .unwrap()
                .unwrap()
        );

        assert!(
            commands
                .send(WorkerCommand::Foreground(
                    1,
                    Command::Edit(5, destination(), edit("last accepted edit", 1)),
                ))
                .is_ok()
        );
        // The current-thread executor cannot poll the command until this task yields.
        authority.store(2, Ordering::Release);
        assert!(
            commands
                .send(WorkerCommand::Foreground(1, Command::SignOut(5)))
                .is_ok()
        );
        let (reply, result) = oneshot::channel();
        assert!(commands.send(WorkerCommand::Deactivate(1, reply)).is_ok());
        assert!(
            timeout(Duration::from_secs(5), result)
                .await
                .unwrap()
                .unwrap()
        );
        assert!(
            commands
                .send(WorkerCommand::Foreground(
                    1,
                    Command::Edit(5, destination(), edit("stale after deactivation", 2)),
                ))
                .is_ok()
        );

        authority.store(3, Ordering::Release);
        let (reply, result) = oneshot::channel();
        assert!(
            commands
                .send(WorkerCommand::Activate(
                    3,
                    ForegroundPorts::default(),
                    reply
                ))
                .is_ok()
        );
        assert!(
            timeout(Duration::from_secs(5), result)
                .await
                .unwrap()
                .unwrap()
        );
        for (activation, epoch) in [(1, 5), (3, 4)] {
            assert!(
                commands
                    .send(WorkerCommand::Foreground(
                        activation,
                        Command::Edit(epoch, destination(), edit("stale in the new visit", 3)),
                    ))
                    .is_ok()
            );
        }
        drop(commands);
        let exit = timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        let outcome = match &exit {
            WorkerExit::Stopped(true) => "stopped with save confirmed",
            WorkerExit::Stopped(false) => "stopped without save confirmation",
            WorkerExit::DraftsHeld(_) => "drafts held",
        };
        // Keep a held writer alive while observing disk. Dropping it can
        // retry the write. Use the original reader to avoid opening a new generation.
        let record = disk.try_draft("room", None);
        let disk_state = match record.as_deref() {
            Ok("last accepted edit") => "last accepted edit present",
            Ok("old saved draft") => "initial draft still present",
            Ok("") => "empty or absent",
            Ok(_) => "unexpected draft",
            Err(_) => "draft read failed",
        };
        assert!(
            matches!(&exit, WorkerExit::Stopped(true)),
            "expected a confirmed stop, got {outcome}; disk: {disk_state}"
        );
        assert!(
            matches!(record.as_deref(), Ok("last accepted edit")),
            "expected the accepted edit on disk; disk: {disk_state}"
        );
    }

    #[tokio::test]
    async fn closed_command_channel_hands_back_a_writer_with_unsaved_edits() {
        for stall_writer in [false, true] {
            let profile = tempfile::tempdir().unwrap();
            let open = || {
                LocalState::open_at(profile.path(), "https://example.invalid", "viewer").unwrap()
            };
            open().set_draft("room", None, "old saved draft").unwrap();
            let writer = DraftWriter::start(open(), || {}).unwrap();
            let lock = profile.path().join("drafts-v1/.updates.lock");
            let pause = if stall_writer {
                Some(writer.pause())
            } else {
                fs::remove_file(&lock).unwrap();
                fs::create_dir(&lock).unwrap();
                None
            };
            assert!(writer.edit(destination(), edit("last unwritten draft", 1)));
            let controller = Controller {
                writer: Some(writer),
                ..Controller::default()
            };
            let Worker { commands, task } = held(controller).resume(|_: &u64| false, |_| {});
            drop(commands);
            let WorkerExit::DraftsHeld(held) = timeout(Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap()
            else {
                panic!("a failed save released the worker");
            };
            if let Some(pause) = pause {
                pause.send(()).unwrap();
            } else {
                fs::remove_dir(&lock).unwrap();
            }
            assert!(held.controller.writer.as_ref().unwrap().fence());
            assert!(matches!(
                timeout(Duration::from_secs(5), held.finish(ExitMode::Save))
                    .await
                    .unwrap(),
                WorkerExit::Stopped(true)
            ));
            assert_eq!(
                open().try_draft("room", None).unwrap(),
                "last unwritten draft"
            );
        }
    }

    #[tokio::test]
    async fn closed_command_channel_hands_back_retained_input_until_explicit_discard() {
        use crate::controller::{RetainedDraftInput, session_binding::Remember};
        use std::collections::HashMap;

        let sessions = open_sessions().unwrap();
        let saved = SavedSession {
            server: "https://example.invalid".into(),
            user_id: "viewer".into(),
            token: "fixture".into(),
            login_session: false,
        };
        let Remember::SessionOnly(binding) = sessions.remember_verified(&saved, None).unwrap()
        else {
            panic!("expected a temporary binding");
        };
        let draft = edit("retained text", 7);
        let controller = Controller {
            retained_draft_inputs: vec![RetainedDraftInput {
                restore_receipts: HashMap::new(),
                continuity: None,
                binding,
                epoch: 4,
                edits: HashMap::from([(destination(), draft.clone())]),
            }],
            ..Controller::default()
        };
        let Worker { commands, task } = held(controller).resume(|_: &u64| false, |_| {});
        drop(commands);
        let WorkerExit::DraftsHeld(held) = timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("retained input was released");
        };
        let WorkerExit::DraftsHeld(held) = held.finish(ExitMode::Save).await else {
            panic!("retry silently discarded retained input");
        };
        assert_eq!(
            held.controller.retained_draft_inputs[0].edits[&destination()],
            draft
        );
        assert!(matches!(
            held.finish(ExitMode::DiscardUnwritten).await,
            WorkerExit::Stopped(true)
        ));
    }

    #[tokio::test]
    async fn writer_continuity_survives_catalog_failure_at_expiry() {
        exercise_writer_continuity_at_expiry(false).await;
    }

    #[tokio::test]
    async fn writer_continuity_at_expiry_rejects_external_sign_out() {
        exercise_writer_continuity_at_expiry(true).await;
    }

    async fn exercise_writer_continuity_at_expiry(external_sign_out: bool) {
        use crate::controller::send_tests::{credentials, finish, logout_fixture};
        use std::collections::HashMap;

        let (listener, client) = logout_fixture(false).await;
        let handle = |generation: u8| {
            serde_json::from_value::<SessionHandle>(serde_json::json!({
                "account": "1".repeat(64), "generation": format!("{generation:064x}")
            }))
            .unwrap()
        };
        let original = handle(1);
        let profile = credentials::SharedProfile::new(vec![(
            original.clone(),
            credentials::verified(&client),
        )]);
        timeout(Duration::from_secs(5), profile.scope(async {
            let mut controller = Controller {
                epoch: 5,
                managed_runtime: true,
                ..Controller::default()
            };
            let install = |controller: &mut Controller, handle: &SessionHandle| {
                let binding = fixture_remembered_binding(&client, handle);
                controller.install_authenticated(&open_sessions().unwrap(), client.clone(), binding, true);
                assert!(controller.writer.is_some());
                let room = destination();
                controller.workspace.selection.room(Some(room.room));
                controller.view_ready = Some(controller.workspace.selection.clone());
            };
            install(&mut controller, &original);
            assert!(controller.writer_continuity.is_some());
            controller.draft_display.render(&controller.snapshot(), &HashMap::new());
            controller.refresh_directory();

            let (mut stream, _) = listener.accept().await.unwrap();
            let (headers, _) = request_with_headers(&mut stream).await;
            assert!(headers.starts_with("GET /chat/api/v4/users/me/teams "));
            profile.set_catalog_available(false);
            stream.write_all(b"HTTP/1.1 401 Unauthorized\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").await.unwrap();
            drop(stream);
            finish(&mut controller).await;
            assert!(controller.client.is_none());
            assert!(controller.retirement.is_some(), "the catalogue outage must defer expiry cleanup");

            let late = edit("last renderer input", 7);
            controller.draft_display.render(&controller.snapshot(), &HashMap::from([(destination(), late.clone())]));
            assert!(controller.save_expired_drafts());
            assert_eq!(controller.retained_draft_inputs[0].edits[&destination()], late);
            assert!(controller.retained_draft_inputs[0].continuity.is_some());

            profile.set_catalog_available(true);
            if external_sign_out {
                let handle = original.clone();
                let server = client.server().to_owned();
                let user = client.me().id.clone();
                assert_eq!(
                    profile.spawn(async move { credentials::FakeCatalog.sign_out(&handle, &server, &user).unwrap() })
                        .await.unwrap(),
                    local_state::SessionRemoval::Removed
                );
            }
            assert!(controller.ready_for_authentication());
            let replacement = handle(2);
            profile.remember_after_expiry(replacement.clone(), credentials::verified(&client));
            let room = destination();
            credentials::FakeCatalog.open_local_state(&replacement, client.server(), &client.me().id)
                .unwrap().unwrap().set_draft(&room.room, None, "newer saved draft").unwrap();
            install(&mut controller, &replacement);
            assert_eq!(controller.retained_draft_panel().channel, !external_sign_out);
            assert_eq!(controller.store.as_ref().unwrap().try_draft(&room.room, None).unwrap(), "newer saved draft");
            assert!(controller.stop_account(ExitMode::DiscardUnwritten).await);
        })).await.unwrap();
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum RetainedRetry {
        Resume,
        Replace,
        Cancel,
        ResumeAfterConcurrentReplacement,
        RetryAfterSignOut,
        RetryWhileVacantAfterSignOut,
        RetryAfterTwoReplacements,
        ConcurrentGeneration,
        ConcurrentSelection,
    }

    #[tokio::test]
    async fn parked_expired_worker_reopens_only_for_a_new_verified_generation() {
        exercise_retained_worker_reauthentication(RetainedRetry::Resume).await;
    }

    #[tokio::test]
    async fn revoked_selected_generation_recovers_with_fresh_manual_login() {
        exercise_retained_worker_reauthentication(RetainedRetry::Replace).await;
    }

    #[tokio::test]
    async fn cancelled_replacement_preserves_retained_input_before_writer_open() {
        exercise_retained_worker_reauthentication(RetainedRetry::Cancel).await;
    }

    #[tokio::test]
    async fn late_401_preserves_concurrently_replaced_generation_and_retained_input() {
        exercise_retained_worker_reauthentication(RetainedRetry::ConcurrentGeneration).await;
    }

    #[tokio::test]
    async fn late_401_preserves_concurrently_selected_account_and_retained_input() {
        exercise_retained_worker_reauthentication(RetainedRetry::ConcurrentSelection).await;
    }

    #[tokio::test]
    async fn fresh_login_recovers_retained_input_after_cancel_and_external_replacement() {
        exercise_retained_worker_reauthentication(RetainedRetry::ResumeAfterConcurrentReplacement)
            .await;
    }

    #[tokio::test]
    async fn fresh_login_after_sign_out_and_reselection_keeps_old_input_private() {
        exercise_retained_worker_reauthentication(RetainedRetry::RetryAfterSignOut).await;
    }

    #[tokio::test]
    async fn fresh_login_after_two_replacements_does_not_overwrite_new_draft() {
        exercise_retained_worker_reauthentication(RetainedRetry::RetryAfterTwoReplacements).await;
    }

    #[tokio::test]
    async fn fresh_login_into_vacant_selection_after_sign_out_must_not_reveal_old_input() {
        exercise_retained_worker_reauthentication(RetainedRetry::RetryWhileVacantAfterSignOut)
            .await;
    }

    async fn exercise_retained_worker_reauthentication(retry: RetainedRetry) {
        use crate::controller::{
            RetainedDraftInput,
            send_tests::credentials::{FakeCatalog, SharedProfile},
        };
        use std::collections::HashMap;

        let (listener, old_client) = loopback_client().await;
        let (_other_listener, other_client) = loopback_client().await;
        let authenticate = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (headers, _) = request_with_headers(&mut stream).await;
            assert!(headers.starts_with("GET /api/v4/users/me "));
            assert!(headers.contains("Bearer renewed-fixture"));
            let body = br#"{"id":"viewer","username":"fixture"}"#;
            stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n", body.len()).as_bytes()).await.unwrap();
            stream.write_all(body).await.unwrap();
        };
        let (renewed_client, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(
                Client::resume(old_client.server(), "renewed-fixture"),
                authenticate
            )
        })
        .await
        .unwrap();
        let renewed_client = renewed_client.unwrap();
        let handle = |generation: u8| {
            serde_json::from_value::<SessionHandle>(serde_json::json!({
                "account": "1".repeat(64), "generation": format!("{generation:064x}")
            }))
            .unwrap()
        };
        let (old, superseded, renewed) = (handle(1), handle(2), handle(5));
        let saved = |client: &Client| SavedSession {
            server: client.server().into(),
            user_id: client.me().id.clone(),
            token: client.token().into(),
            login_session: client.is_login_session(),
        };
        let b: SessionHandle = serde_json::from_value(serde_json::json!({
            "account": "2".repeat(64), "generation": "1".repeat(64)
        }))
        .unwrap();
        let saved_b = saved(&other_client);
        let profile = SharedProfile::new(vec![
            (old.clone(), saved(&old_client)),
            (b.clone(), saved(&other_client)),
        ]);
        timeout(
            Duration::from_secs(8),
            profile.scope(async {
                let mut b_store = FakeCatalog
                    .open_local_state(&b, &saved_b.server, &saved_b.user_id)
                    .unwrap()
                    .unwrap();
                b_store.set_draft("room", None, "separate B draft").unwrap();
                let revision = FakeCatalog.index().unwrap().active_revision;
                let (mut prior, _) = AccountSwitch::prepare(&old, None, revision)
                    .unwrap()
                    .unwrap()
                    .verify(old_client)
                    .unwrap()
                    .unwrap();
                prior.manual_sign_in = true;
                let a = edit("last input before expiry", 7);
                let state = held(Controller {
                    epoch: 5,
                    managed_runtime: true,
                    retained_draft_inputs: vec![RetainedDraftInput {
                        restore_receipts: HashMap::new(),
                        continuity: RetainedContinuity::capture(&prior.binding),
                        binding: prior.binding.clone(),
                        epoch: 4,
                        edits: HashMap::from([(destination(), a.clone())]),
                    }],
                    ..Controller::default()
                });
                let Worker { commands, task } = state.resume(|_: &u64| false, |_| {});
                let (reply, result) = oneshot::channel();
                assert!(
                    commands
                        .send(WorkerCommand::ParkExpiredForReauth(other_client, reply))
                        .is_ok()
                );
                assert!(!result.await.unwrap());
                let (reply, result) = oneshot::channel();
                assert!(
                    commands
                        .send(WorkerCommand::ParkExpiredForReauth(
                            renewed_client.clone(),
                            reply
                        ))
                        .is_ok()
                );
                assert!(result.await.unwrap());
                let WorkerExit::DraftsHeld(mut state) = task.await.unwrap() else {
                    panic!("the original owner must be returned")
                };
                assert!(!state.authorize_retained_reauth(&prior));
                assert!(state.controller.writer.is_none());
                assert_eq!(
                    FakeCatalog.forget(&old).unwrap(),
                    local_state::SessionRemoval::Removed
                );

                profile.remember_after_expiry(superseded.clone(), saved(&renewed_client));
                let revision = FakeCatalog.index().unwrap().active_revision;
                let (mut outdated, _) = AccountSwitch::prepare(&superseded, None, revision)
                    .unwrap()
                    .unwrap()
                    .verify(renewed_client.clone())
                    .unwrap()
                    .unwrap();
                outdated.manual_sign_in = true;
                assert!(state.authorize_retained_reauth(&outdated));
                assert_eq!(
                    FakeCatalog.forget(&superseded).unwrap(),
                    local_state::SessionRemoval::Removed
                );
                assert!(!state.reauthenticate_retained(outdated));
                assert!(state.controller.writer.is_none());
                assert_eq!(
                    state.controller.retained_draft_inputs[0].edits[&destination()],
                    a
                );

                for (staged, replace) in [(handle(3), false), (handle(4), true)] {
                    profile.remember_after_expiry(staged.clone(), saved(&renewed_client));
                    let revision = FakeCatalog.index().unwrap().active_revision;
                    let (mut verified, proof) = AccountSwitch::prepare(&staged, None, revision)
                        .unwrap()
                        .unwrap()
                        .verify(renewed_client.clone())
                        .unwrap()
                        .unwrap();
                    verified.manual_sign_in = true;
                    assert!(state.authorize_retained_reauth(&verified));

                    let (opened, wait_for_writer) = oneshot::channel();
                    let previous = staged.clone();
                    let other_profile = profile.clone();
                    let replacement = renewed.clone();
                    let credentials = saved(&renewed_client);
                    let decision = profile.spawn(async move {
                        wait_for_writer.await.unwrap();
                        if replace {
                            assert_eq!(
                                FakeCatalog.forget(&previous).unwrap(),
                                local_state::SessionRemoval::Removed
                            );
                            other_profile.remember_after_expiry(replacement, credentials);
                        }
                        !replace
                    });
                    assert!(state.reauthenticate_retained(verified));
                    assert!(state.controller.writer.is_some());
                    opened.send(()).unwrap();
                    let cancelled = decision.await.unwrap();
                    let confirmed = state
                        .confirm_retained_reauth(|| {
                            if cancelled {
                                Ok(None)
                            } else {
                                proof.commit().map_err(|error| error.to_string())
                            }
                        })
                        .await
                        .unwrap();
                    assert!(confirmed.is_none());
                    assert!(state.controller.writer.is_none());
                    assert!(state.controller.client.is_none());
                    assert_eq!(state.controller.retained_draft_inputs.len(), 1);
                    assert_eq!(
                        state.controller.retained_draft_inputs[0].edits[&destination()],
                        a
                    );
                    if cancelled {
                        assert_eq!(
                            FakeCatalog.forget(&staged).unwrap(),
                            local_state::SessionRemoval::Removed
                        );
                    }
                }

                let login = async {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let (headers, _) = request_with_headers(&mut stream).await;
                    assert!(headers.starts_with("POST /api/v4/users/login "));
                    let body = r#"{"id":"viewer","username":"fixture"}"#;
                    stream.write_all(format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nToken: retry-fixture\r\nContent-Length: {}\r\n\r\n{body}", body.len()
                    ).as_bytes()).await.unwrap();
                };
                let (manual_client, ()) = tokio::join!(
                    Client::login(renewed_client.server(), "fixture", "fixture-password"),
                    login
                );
                let manual_client = manual_client.unwrap();
                let candidate_handle = handle(6);
                let concurrent_handle = handle(7);
                let resume_after_replacement = retry == RetainedRetry::ResumeAfterConcurrentReplacement;
                let vacant_after_sign_out = retry == RetainedRetry::RetryWhileVacantAfterSignOut;
                let refused_retry = vacant_after_sign_out || matches!(
                    retry, RetainedRetry::RetryAfterSignOut | RetainedRetry::RetryAfterTwoReplacements
                );
                let retry_after_cancel = resume_after_replacement || refused_retry;
                let should_activate =
                    matches!(retry, RetainedRetry::Resume | RetainedRetry::Replace) || resume_after_replacement;
                let recovered = match retry {
                    RetainedRetry::Resume => &renewed,
                    RetainedRetry::ResumeAfterConcurrentReplacement => &concurrent_handle,
                    _ => &candidate_handle,
                };
                let replacement = saved(&manual_client);
                if matches!(retry, RetainedRetry::Replace | RetainedRetry::Cancel | RetainedRetry::ConcurrentSelection)
                    || retry_after_cancel
                {
                    profile.allow_manual_login(candidate_handle.clone(), saved(&manual_client));
                }

                let revision = FakeCatalog.index().unwrap().active_revision;
                let (mut verified, proof) = AccountSwitch::prepare(&renewed, None, revision)
                    .unwrap()
                    .unwrap()
                    .verify(renewed_client)
                    .unwrap()
                    .unwrap();
                verified.manual_sign_in = true;
                assert!(state.authorize_retained_reauth(&verified));
                assert!(!state.can_resume_retained(&old));
                assert!(state.can_resume_retained(&renewed));
                let selected_by_other = renewed.clone();
                let candidate = crate::account_dispatch::VerifiedSwitch {
                    target: renewed.clone(),
                    account: verified,
                    confirm: Box::new(move || {
                        // This callback runs after the provisional writer opens.
                        assert!(FakeCatalog.set_active(&selected_by_other).unwrap());
                        let result = proof.commit()?;
                        assert!(result.is_none());
                        Ok(result)
                    }),
                };
                let ticket = crate::account_dispatch::SwitchTicket::default();
                let cancellation = ticket.clone();
                let fixture = profile.clone();
                let external_a = concurrent_handle.clone();
                let pending = candidate_handle.clone();
                let selected = renewed.clone();
                let external_b = b.clone();
                let verify_selected = tokio::spawn(async move {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let (headers, _) = request_with_headers(&mut stream).await;
                    assert!(headers.starts_with("GET /api/v4/users/me "));
                    assert!(headers.contains("Bearer renewed-fixture"));
                    let (status, body) = if retry == RetainedRetry::Resume {
                        ("200 OK", r#"{"id":"viewer","username":"fixture"}"#)
                    } else {
                        ("401 Unauthorized", r#"{"status_code":401}"#)
                    };
                    stream.write_all(format!("HTTP/1.1 {status}\r\n").as_bytes()).await.unwrap();
                    // Hold the response headers so the competing catalogue write
                    // completes before the dispatcher can act on this status.
                    let external = match retry {
                        RetainedRetry::ConcurrentGeneration | RetainedRetry::ConcurrentSelection => {
                            let profile = fixture.clone();
                            Some(fixture.spawn(async move {
                                let index = FakeCatalog.index().unwrap();
                                assert_eq!(index.active.as_ref(), Some(&selected));
                                if retry == RetainedRetry::ConcurrentGeneration {
                                    let newer = SavedSession {
                                        server: replacement.server.clone(),
                                        user_id: replacement.user_id.clone(),
                                        token: "other-instance-fixture".into(),
                                        login_session: true,
                                    };
                                    profile.allow_manual_login(external_a.clone(), SavedSession {
                                        server: newer.server.clone(),
                                        user_id: newer.user_id.clone(),
                                        token: newer.token.clone(),
                                        login_session: newer.login_session,
                                    });
                                    assert_eq!(
                                        FakeCatalog.replace_selected_after_reauth(&newer, &selected, index.active_revision).unwrap(),
                                        Some(external_a)
                                    );
                                    profile.allow_manual_login(pending, replacement);
                                } else {
                                    assert!(FakeCatalog.set_active(&external_b).unwrap());
                                }
                                FakeCatalog.index().unwrap()
                            }).await.unwrap())
                        }
                        _ if retry == RetainedRetry::Cancel || retry_after_cancel => {
                            // The next index read belongs to the new generation's proof.
                            fixture.after_next_index_snapshot(move || assert!(cancellation.cancel()));
                            None
                        }
                        _ => None,
                    };
                    stream.write_all(format!(
                        "Content-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()
                    ).as_bytes()).await.unwrap();
                    drop(stream);
                    if retry_after_cancel {
                        let body = r#"{"id":"viewer","username":"fixture"}"#;
                        let (mut stream, _) = listener.accept().await.unwrap();
                        let (headers, _) = request_with_headers(&mut stream).await;
                        assert!(headers.starts_with("POST /api/v4/users/login "));
                        stream.write_all(format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nToken: next-manual-fixture\r\nContent-Length: {}\r\n\r\n{body}", body.len()
                        ).as_bytes()).await.unwrap();
                        drop(stream);
                        if resume_after_replacement {
                            let (mut stream, _) = listener.accept().await.unwrap();
                            let (headers, _) = request_with_headers(&mut stream).await;
                            assert!(headers.starts_with("GET /api/v4/users/me "));
                            assert!(headers.contains("Bearer other-instance-fixture"));
                            stream.write_all(format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()
                            ).as_bytes()).await.unwrap();
                        }
                    }
                    external
                });
                let resume_after_cancel = async {
                    let renewed_handle = candidate_handle.clone();
                    let external = concurrent_handle.clone();
                    let fixture = profile.clone();
                    let replacement = SavedSession {
                        server: prior.client.server().into(),
                        user_id: prior.client.me().id.clone(),
                        token: "other-instance-fixture".into(),
                        login_session: true,
                    };
                    let selected_revision = profile.spawn(async move {
                        let index = FakeCatalog.index().unwrap();
                        assert_eq!(index.active.as_ref(), Some(&renewed_handle));
                        if retry == RetainedRetry::RetryAfterSignOut || vacant_after_sign_out {
                            FakeCatalog.open_local_state(&renewed_handle, &replacement.server, &replacement.user_id)
                                .unwrap().unwrap().set_draft("room", None, "draft removed at sign-out").unwrap();
                            assert_eq!(
                                FakeCatalog.sign_out(&renewed_handle, &replacement.server, &replacement.user_id).unwrap(),
                                local_state::SessionRemoval::Removed
                            );
                            assert!(FakeCatalog.index().unwrap().active.is_none());
                            if vacant_after_sign_out {
                                fixture.allow_manual_login(external, SavedSession {
                                    token: "next-manual-fixture".into(),
                                    ..replacement
                                });
                                return FakeCatalog.index().unwrap().active_revision;
                            }
                            fixture.remember_after_expiry(external.clone(), SavedSession {
                                server: replacement.server.clone(),
                                user_id: replacement.user_id.clone(),
                                token: replacement.token.clone(),
                                login_session: replacement.login_session,
                            });
                            assert_eq!(
                                FakeCatalog.open_local_state(&external, &replacement.server, &replacement.user_id)
                                    .unwrap().unwrap().try_draft("room", None).unwrap(),
                                ""
                            );
                            assert!(FakeCatalog.set_active(&external).unwrap());
                        } else {
                            let first = if retry == RetainedRetry::RetryAfterTwoReplacements { handle(8) } else { external.clone() };
                            for next in [first, external.clone()] {
                                let index = FakeCatalog.index().unwrap();
                                let current = index.active.unwrap();
                                if current == next {
                                    break;
                                }
                                fixture.allow_manual_login(next.clone(), SavedSession {
                                    server: replacement.server.clone(),
                                    user_id: replacement.user_id.clone(),
                                    token: replacement.token.clone(),
                                    login_session: replacement.login_session,
                                });
                                assert_eq!(
                                    FakeCatalog.replace_selected_after_reauth(&replacement, &current, index.active_revision).unwrap(),
                                    Some(next)
                                );
                            }
                        }
                        FakeCatalog
                            .open_local_state(&external, &replacement.server, &replacement.user_id)
                            .unwrap()
                            .unwrap()
                            .set_draft("room", None, "draft already saved by A3")
                            .unwrap();
                        let current = FakeCatalog.index().unwrap();
                        let advance = if refused_retry { 2 } else { 1 };
                        assert_eq!(current.active_revision, index.active_revision + advance);
                        current.active_revision
                    }).await.unwrap();
                    let client = Client::login(prior.client.server(), "fixture", "fixture-password").await.unwrap();
                    ((!vacant_after_sign_out).then(|| concurrent_handle.clone()), selected_revision, client)
                };
                let state = crate::account_dispatch::tests::expired_worker_tests::retry_selected_retained_owner(
                    state, old, candidate, manual_client, should_activate.then_some(recovered), ticket,
                    (|| {
                        let index = FakeCatalog.index().unwrap();
                        assert_eq!(index.active.as_ref(), Some(&renewed));
                        assert_ne!(index.active_revision, revision);
                        index.active_revision
                    }, retry_after_cancel.then_some(resume_after_cancel)),
                ).await;
                let concurrent = verify_selected.await.unwrap();
                if !should_activate {
                    assert!(state.controller.writer.is_none());
                    assert!(state.controller.client.is_none());
                    let index = FakeCatalog.index().unwrap();
                    if let Some(external) = concurrent {
                        assert_eq!(index.active, external.active);
                        assert_eq!(index.active_revision, external.active_revision);
                        assert_eq!(index.profiles, external.profiles);
                        assert!(FakeCatalog.load(&candidate_handle).unwrap().is_none());
                        assert!(state.can_resume_retained(&renewed));
                        if retry == RetainedRetry::ConcurrentGeneration {
                            assert_eq!(index.active.as_ref(), Some(&concurrent_handle));
                            assert_eq!(FakeCatalog.load(&concurrent_handle).unwrap().unwrap().token, "other-instance-fixture");
                            assert!(FakeCatalog.load(&renewed).unwrap().is_none());
                        } else {
                            assert_eq!(index.active.as_ref(), Some(&b));
                            assert_eq!(FakeCatalog.load(&renewed).unwrap().unwrap().token, "renewed-fixture");
                        }
                        assert_eq!(FakeCatalog.load(&b).unwrap().unwrap().token, saved_b.token);
                    } else if vacant_after_sign_out {
                        assert!(index.active.is_none());
                        assert!(!state.controller.retained_draft_panel().unavailable);
                    } else if refused_retry {
                        assert_eq!(index.active.as_ref(), Some(&concurrent_handle));
                        assert!(!state.can_retry_selected_retained(&concurrent_handle, index.active_revision));
                        assert!(!state.controller.retained_draft_panel().unavailable);
                        assert_eq!(
                            FakeCatalog.open_local_state(&concurrent_handle, prior.client.server(), &prior.client.me().id)
                                .unwrap().unwrap().try_draft("room", None).unwrap(),
                            "draft already saved by A3"
                        );
                    } else {
                        assert!(state.can_resume_retained(recovered));
                        assert_eq!(index.active.as_ref(), Some(recovered));
                        assert!(state.can_retry_selected_retained(&concurrent_handle, index.active_revision + 1));
                        assert!(!state.can_retry_selected_retained(&concurrent_handle, index.active_revision + 2));
                        assert!(!state.can_retry_selected_retained(&b, index.active_revision + 1));
                    }
                    assert_eq!(state.controller.retained_draft_inputs.len(), 1);
                    assert_eq!(state.controller.retained_draft_inputs[0].edits[&destination()], a);
                    assert_eq!(b_store.try_draft("room", None).unwrap(), "separate B draft");
                    assert!(matches!(
                        state.finish(ExitMode::DiscardUnwritten).await,
                        WorkerExit::Stopped(true)
                    ));
                    return;
                }
                assert!(state.controller.writer.is_some());
                assert!(state.retained_reauth_generation.is_none());
                assert!(state.controller.retained_review.manual_sign_in);
                let index = FakeCatalog.index().unwrap();
                assert_eq!(index.active.as_ref(), Some(recovered));
                assert!(index.profiles.contains(&b));
                if retry_after_cancel {
                    assert!(FakeCatalog.load(&candidate_handle).unwrap().is_none());
                    assert_eq!(FakeCatalog.load(&concurrent_handle).unwrap().unwrap().token, "other-instance-fixture");
                    assert_eq!(state.controller.client.as_ref().unwrap().token(), "other-instance-fixture");
                    assert_eq!(
                        state.controller.store.as_ref().unwrap().try_draft("room", None).unwrap(),
                        "draft already saved by A3"
                    );
                }
                if retry == RetainedRetry::Replace {
                    assert!(!index.profiles.contains(&renewed));
                    assert_eq!(state.controller.client.as_ref().unwrap().token(), "retry-fixture");
                }
                assert_eq!(
                    state
                        .controller
                        .session
                        .as_ref()
                        .unwrap()
                        .remembered_handle(),
                    Some(recovered)
                );
                assert_eq!(state.controller.retained_draft_inputs.len(), 1);
                assert_eq!(
                    state.controller.retained_draft_inputs[0].edits[&destination()],
                    a
                );
                assert!(state.controller.workspace.drafts.entries.is_empty());
                assert_eq!(b_store.try_draft("room", None).unwrap(), "separate B draft");
                assert!(
                    state
                        .controller
                        .store
                        .as_ref()
                        .unwrap()
                        .pending_sends()
                        .unwrap()
                        .is_empty()
                );
                assert!(matches!(
                    state.finish(ExitMode::DiscardUnwritten).await,
                    WorkerExit::Stopped(true)
                ));
            }),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn detaching_drains_a_receipt_and_keeps_background_delivery_scoped() {
        let (listener, client) = loopback_client().await;
        let profile = tempfile::tempdir().unwrap();
        let mut store = LocalState::open_at(profile.path(), client.server(), "viewer").unwrap();
        let pending_send = PendingSend {
            pending_id: "held-ack".into(),
            channel_id: "room".into(),
            root_id: None,
            body: "sent draft".into(),
            file_ids: vec![],
        };
        store.set_draft("room", None, "sent draft").unwrap();
        store.record_send(&pending_send).unwrap();
        store.set_draft("room", None, "newer input").unwrap();
        let writer_store = LocalState::open_at(profile.path(), client.server(), "viewer").unwrap();
        let writer = DraftWriter::start(writer_store, || {}).unwrap();
        let mut controller = Controller {
            client: Some(client),
            store: Some(store),
            writer: Some(writer),
            foreground: false,
            managed_runtime: true,
            epoch: 5,
            ..Controller::default()
        };
        let original_visibility = controller.visibility.clone();
        controller.workspace.selection.room(Some("room".into()));
        controller.workspace.posts = vec![post("tail", "")];
        controller.view_ready = Some(controller.workspace.selection.clone());
        controller.restore_attempts();
        let now = Instant::now();
        let visible = VisibleRoom {
            epoch: controller.epoch,
            intent: controller.intent,
            selection: controller.workspace.selection.clone(),
            latest_post: "tail".into(),
            since: now - Duration::from_secs(1),
            sampled: now,
        };
        *original_visibility.lock().unwrap() = Some(visible.clone());
        controller.request_unread("room".into(), "tail".into());
        controller.maybe_mark_unread();
        controller.maybe_mark_read(now);
        assert!(controller.receipt_job.is_none());
        controller.foreground = true;
        controller.maybe_mark_read(now);
        assert!(controller.receipt_job.is_some());
        let (mut receipt, _) = timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let (headers, _) = request_with_headers(&mut receipt).await;
        assert!(headers.starts_with("POST /api/v4/channels/members/me/view "));

        let epoch = controller.epoch;
        let old_intent = controller.intent;
        let old_generation = controller.receipt_generation;
        timeout(Duration::from_secs(5), controller.detach_foreground())
            .await
            .unwrap();
        assert!(controller.receipt_job.is_none() && controller.receipt_drained.is_none());
        assert!(original_visibility.lock().unwrap().is_none());
        *original_visibility.lock().unwrap() = Some(visible);
        controller.request_unread("room".into(), "tail".into());
        controller.maybe_mark_read(now);
        controller.refresh_view();
        assert!(controller.receipt_job.is_none() && controller.view_job.is_none());
        assert!(controller.visibility.lock().unwrap().is_none());
        drop(receipt);

        controller.complete(Job::Delivery(
            epoch,
            Destination {
                room: "room".into(),
                root: None,
            },
            pending_send.pending_id.clone(),
            Ok(Some(post("sent", &pending_send.pending_id))),
            false,
        ));
        let store = controller.store.as_ref().unwrap();
        assert!(store.pending_sends().unwrap().is_empty());
        assert_eq!(store.try_draft("room", None).unwrap(), "newer input");

        let ports = ForegroundPorts::default();
        let slot = ports.slot.clone();
        controller.attach_foreground(ports);
        assert!(controller.intent > old_intent);
        let fresh_directory = controller.directory_id;
        controller.complete(Job::Read(epoch, old_generation, Ok(())));
        assert_eq!(controller.directory_id, fresh_directory);
        assert!(controller.foreground_snapshot().posts.is_empty());
        assert!(slot.lock().unwrap().is_none());
        controller.stop_account(ExitMode::Save).await;
    }

    #[tokio::test]
    async fn account_retirement_waits_for_the_writer_even_when_discarding() {
        let profile = tempfile::tempdir().unwrap();
        let open =
            || LocalState::open_at(profile.path(), "https://example.invalid", "viewer").unwrap();
        open().set_draft("room", None, "durable draft").unwrap();
        let writer = DraftWriter::start(open(), || {}).unwrap();
        let pause = writer.pause();
        assert!(writer.edit(
            Destination {
                room: "room".into(),
                root: None
            },
            Draft {
                text: "unwritten draft".into(),
                edit: 1
            },
        ));
        let mut controller = Controller {
            writer: Some(writer),
            ..Controller::default()
        };
        let stop = controller.stop_account(ExitMode::DiscardUnwritten);
        tokio::pin!(stop);
        tokio::select! {
            saved = &mut stop => panic!("retired with writer still held: {saved}"),
            _ = tokio::task::yield_now() => {}
        }
        let _ = pause.send(());
        assert!(timeout(Duration::from_secs(5), stop).await.unwrap());
        assert_eq!(open().try_draft("room", None).unwrap(), "durable draft");
    }
}

#[cfg(test)]
mod deferred_navigation_invalidation_test;

#[cfg(test)]
mod private_link_visit_test;
