mod account_dispatch;
#[cfg(test)]
mod account_notification_visit_test;
mod account_runtime;
#[cfg(test)]
mod account_ui_test;
mod accounts;
mod appearance;
mod channel_directory;
mod composer;
mod controller;
mod draft_io;
mod drafts_panel;
#[cfg(target_os = "linux")]
mod file_portal;
mod forward;
mod login_form;
mod media;
mod navigation_history;
mod notifications;
mod post_actions;
mod posting_access;
mod presence;
mod quick_switch;
mod reactions;
mod retained_drafts;
mod rich_body;
mod room_membership;
mod shutdown;
mod sidebar_categories;
mod sidebar_filter;
#[cfg(test)]
mod slint_event_loop_test;
mod thread_inbox;
#[cfg(test)]
mod timeline_focus_test;
#[cfg(target_os = "macos")]
mod window_state;
mod workspace;

use controller::{ClientSlot, Command, Navigation, PostLine, Snapshot, Visibility, VisibleRoom};
use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};
use slint::{ComponentHandle, FilterModel, Model, ModelRc, Timer, TimerMode, VecModel};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    future::Future,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{sync::mpsc, time::Instant};
use workspace::{Destination, Draft};

slint::include_modules!();

#[cfg(test)]
mod sign_in_tests {
    use super::*;
    use slint::{PhysicalSize, platform::WindowEvent};

    #[test]
    fn authenticator_retry_uses_only_the_code_and_escape_returns_to_an_empty_password() {
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1180, 700));
        ui.show().unwrap();
        let logins = Rc::new(RefCell::new(Vec::new()));
        let submitted = logins.clone();
        ui.on_login(move |server, name, password| {
            assert_eq!(server.as_str(), "https://mattermost.example.com");
            assert_eq!(name.as_str(), "fixture-user");
            submitted.borrow_mut().push(password.to_string());
        });
        let codes = Rc::new(RefCell::new(Vec::new()));
        let submitted = codes.clone();
        ui.on_verify_code(move |code| submitted.borrow_mut().push(code.to_string()));
        let target = ui.as_weak();
        ui.on_cancel_verification(move || target.unwrap().set_mfa_required(false));
        let press = |key: &str| {
            ui.window()
                .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
            ui.window()
                .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(32));
        };

        press("https://mattermost.example.com");
        press("\n");
        press("fixture-user");
        press("\n");
        press("fixture-password");
        press("\n");
        assert_eq!(logins.borrow().as_slice(), ["fixture-password"]);

        ui.set_mfa_required(true);
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(32));
        press("123456");
        press("\n");
        press("654321");
        press("\n");
        assert_eq!(codes.borrow().as_slice(), ["123456", "654321"]);
        assert_eq!(logins.borrow().len(), 1);

        press("\u{1b}");
        assert!(!ui.get_mfa_required());
        press("\n");
        assert_eq!(logins.borrow().len(), 1);
        press("replacement-password");
        press("\n");
        assert_eq!(
            logins.borrow().as_slice(),
            ["fixture-password", "replacement-password"]
        );
    }
}

thread_local! {
    static ADDONS: RefCell<Option<Addons>> = const { RefCell::new(None) };
}

struct Addons {
    actions: Rc<post_actions::Actions>,
    reactions: Rc<reactions::Reactions>,
    threads: Rc<thread_inbox::Inbox>,
}

#[derive(Default)]
struct UiState {
    view: Arc<Snapshot>,
    switching_account: bool,
    adding_account: Arc<AtomicBool>,
    #[cfg(target_os = "linux")]
    file_dialog: file_portal::DialogGate,
    edit: u64,
    pending: HashMap<Destination, Draft>,
    forwarded_edits: HashMap<Destination, u64>,
    draft_display: controller::draft_handoff::DraftDisplay,
    positions: HashMap<String, f32>,
    anchors: HashMap<String, StoredAnchor>,
    navigation_history: navigation_history::History,
    thread_opener: Option<ThreadOpener>,
    pending_thread_close: Option<ThreadClose>,
    forward: Option<forward::Active>,
    forward_serial: u64,
}

struct ThreadClose {
    epoch: u64,
    intent: u64,
    selection: workspace::Selection,
}

impl ThreadClose {
    fn matches(&self, view: &Snapshot, intent: u64) -> bool {
        view.signed_in
            && self.epoch == view.epoch
            && self.intent == intent
            && self.selection == view.selection
    }
}

struct ThreadOpener {
    epoch: u64,
    intent: u64,
    team: String,
    room: String,
    post: String,
    thread: Option<String>,
    closing: bool,
}

impl ThreadOpener {
    fn observe(pending: &mut Option<Self>, view: &Snapshot, intent: u64) -> Option<String> {
        let mut opener = pending.take()?;
        if opener.epoch != view.epoch
            || opener.intent != intent
            || !view.signed_in
            || view.workspace_withheld
            || view.denied_rooms.contains_key(&opener.room)
        {
            return None;
        }
        // Managed navigation can temporarily publish an empty workspace while
        // the worker checks the selected conversation.
        if view.intent != intent
            || (view.busy && view.server.is_empty() && view.selection.room.is_none())
        {
            *pending = Some(opener);
            return None;
        }
        if view.selection.team != opener.team || view.selection.room.as_ref() != Some(&opener.room)
        {
            return None;
        }
        if opener.closing {
            return (view.selection.root.is_none()
                && view.posts.iter().any(|post| post.id == opener.post))
            .then_some(opener.post);
        }
        if let Some(thread) = &view.selection.root
            && opener.thread.as_ref().is_none_or(|opened| opened == thread)
        {
            opener.thread = Some(thread.clone());
            *pending = Some(opener);
        }
        None
    }
}

#[derive(Clone, Debug, PartialEq)]
struct StoredAnchor {
    post: String,
    offset: f32,
}

impl UiState {
    fn reading_posts(&self, address: &str) -> Option<&[PostLine]> {
        if let Some(root) = address.strip_prefix("thread:") {
            return (self.view.selection.root.as_deref() == Some(root))
                .then_some(&self.view.replies);
        }
        (self.view.selection.room.as_deref() == Some(address)).then_some(&self.view.posts)
    }

    fn remember_anchor(&mut self, address: String, anchor: ReadingAnchor) {
        let Some(posts) = self.reading_posts(&address) else {
            return;
        };
        if anchor.post_id.is_empty() {
            self.anchors.remove(&address);
        } else if anchor.relative_y.is_finite()
            && posts.iter().any(|post| post.id == anchor.post_id.as_str())
        {
            self.anchors.insert(
                address,
                StoredAnchor {
                    post: anchor.post_id.into(),
                    offset: anchor.relative_y,
                },
            );
        }
    }

    fn recall_anchor(&self, address: &str) -> ReadingAnchor {
        let Some(anchor) = self.anchors.get(address) else {
            return ReadingAnchor::default();
        };
        let row = self
            .reading_posts(address)
            .and_then(|posts| posts.iter().position(|post| post.id == anchor.post))
            .and_then(|index| i32::try_from(index).ok());
        ReadingAnchor {
            post_id: anchor.post.as_str().into(),
            row: row.unwrap_or(-1),
            relative_y: anchor.offset,
        }
    }

    fn edit(&mut self, text: String, reply: bool) -> Option<(u64, Destination, Draft)> {
        if self.switching_account || self.adding_account.load(Ordering::Acquire) {
            return None;
        }
        let key = self.view.selection.destination(reply)?;
        Some(self.record_edit(key, text))
    }

    fn record_edit(&mut self, key: Destination, text: String) -> (u64, Destination, Draft) {
        self.edit += 1;
        let draft = Draft {
            text,
            edit: self.edit,
        };
        self.pending.insert(key.clone(), draft.clone());
        (self.view.epoch, key, draft)
    }

    fn forward_pending_edits(
        &mut self,
        dispatch: &account_dispatch::Handle,
        activation: &account_runtime::Activation,
    ) -> bool {
        let epoch = self.view.epoch;
        self.pending.iter().all(|(destination, draft)| {
            queue_managed_edit(
                dispatch,
                activation,
                &mut self.forwarded_edits,
                epoch,
                destination,
                draft,
            )
        })
    }

    fn draft_text(&mut self, view: &Snapshot, reply: bool) -> String {
        let Some(key) = view.selection.destination(reply) else {
            return String::new();
        };
        let saved = if reply {
            &view.reply_draft
        } else {
            &view.draft
        };
        if let Some(pending) = self.pending.get(&key) {
            if pending.edit > saved.edit {
                return pending.text.clone();
            }
            self.pending.remove(&key);
            self.forwarded_edits.remove(&key);
        }
        saved.text.clone()
    }
}

fn queue_managed_edit(
    dispatch: &account_dispatch::Handle,
    activation: &account_runtime::Activation,
    forwarded: &mut HashMap<Destination, u64>,
    epoch: u64,
    destination: &Destination,
    draft: &Draft,
) -> bool {
    if forwarded
        .get(destination)
        .is_some_and(|revision| *revision >= draft.edit)
    {
        return true;
    }
    if dispatch.foreground(
        activation,
        Command::Edit(epoch, destination.clone(), draft.clone()),
    ) {
        forwarded.insert(destination.clone(), draft.edit);
        true
    } else {
        false
    }
}

type Ui = Arc<Mutex<UiState>>;
type Sender = mpsc::UnboundedSender<Command>;
type LegacyWorker = tokio::task::JoinHandle<Option<controller::runtime::TransferredOwner>>;

enum OwnerTransfer {
    Adopted(account_runtime::Activation),
    SessionOnly,
}

enum OwnerTransferError {
    SourceRetained,
    CatalogUnavailable,
    Unconfirmed,
    DispatcherRetained(String),
    SelectionChanged,
    Unadopted(Box<controller::runtime::TransferredOwner>),
}

// The caller fences editor input and queues its final edits before requesting
// this transfer. Keep the legacy join handle until ownership is acknowledged.
// SessionOnly and SourceRetained leave the source controller running.
#[cfg(test)]
async fn transfer_workspace_owner(
    commands: &Sender,
    legacy: &mut LegacyWorker,
    dispatch: &account_dispatch::Handle,
    epoch: u64,
) -> Result<OwnerTransfer, OwnerTransferError> {
    match reserve_workspace_transfer(commands, dispatch, epoch, None).await? {
        Some(reservation) => adopt_workspace_owner(reservation, legacy, None).await,
        None => Ok(OwnerTransfer::SessionOnly),
    }
}

async fn reserve_workspace_transfer(
    commands: &Sender,
    dispatch: &account_dispatch::Handle,
    epoch: u64,
    startup: Option<Arc<local_state::SessionIndex>>,
) -> Result<Option<account_dispatch::OwnerReservation>, OwnerTransferError> {
    let (reply, result) = tokio::sync::oneshot::channel();
    commands
        .send(Command::DescribeOwner(epoch, reply))
        .map_err(|_| OwnerTransferError::Unconfirmed)?;
    let identity = match result.await.map_err(|_| OwnerTransferError::Unconfirmed)? {
        Some(controller::runtime::OwnerRoute::Remembered(identity)) => identity,
        Some(controller::runtime::OwnerRoute::SessionOnly) => {
            return Ok(None);
        }
        None => return Err(OwnerTransferError::SourceRetained),
    };
    let mut reservation = dispatch
        .reserve_owner(identity.clone())
        .await
        .ok_or(OwnerTransferError::SourceRetained)?;

    reservation.mark_transfer_requested();
    let (reply, result) = tokio::sync::oneshot::channel();
    commands
        .send(Command::TransferOwner(identity, startup, reply))
        .map_err(|_| OwnerTransferError::Unconfirmed)?;
    match result.await.map_err(|_| OwnerTransferError::Unconfirmed)? {
        controller::OwnerTransferReply::Accepted => Ok(Some(reservation)),
        refusal => {
            reservation.release_after_refusal();
            if refusal == controller::OwnerTransferReply::CatalogUnavailable {
                Err(OwnerTransferError::CatalogUnavailable)
            } else {
                Err(OwnerTransferError::SourceRetained)
            }
        }
    }
}

async fn adopt_workspace_owner(
    reservation: account_dispatch::OwnerReservation,
    legacy: impl Future<
        Output = Result<Option<controller::runtime::TransferredOwner>, tokio::task::JoinError>,
    >,
    startup: Option<Arc<local_state::SessionIndex>>,
) -> Result<OwnerTransfer, OwnerTransferError> {
    let owner = legacy
        .await
        .map_err(|_| OwnerTransferError::Unconfirmed)?
        .ok_or(OwnerTransferError::Unconfirmed)?;
    reservation
        .adopt_with_selection(Box::new(owner), startup)
        .await
        .map(OwnerTransfer::Adopted)
        .map_err(|error| match error {
            account_dispatch::OwnerAdoptionError::Unadopted(owner) => {
                OwnerTransferError::Unadopted(owner)
            }
            account_dispatch::OwnerAdoptionError::SelectionChanged => {
                OwnerTransferError::SelectionChanged
            }
            account_dispatch::OwnerAdoptionError::Rejected(message) => {
                OwnerTransferError::DispatcherRetained(message)
            }
            account_dispatch::OwnerAdoptionError::Unconfirmed => OwnerTransferError::Unconfirmed,
        })
}

enum WorkspaceOwner {
    Legacy(Option<LegacyWorker>),
    Managed(account_dispatch::Handle),
    Retained(Box<controller::runtime::TransferredOwner>),
    Drained,
    Unconfirmed,
}

enum Handoff {
    Adopted(account_runtime::Activation),
    Vacant,
    Legacy,
    RetryCatalog,
    Unconfirmed,
}

#[derive(Clone)]
struct WorkspaceOwnership {
    owner: Arc<tokio::sync::Mutex<Option<WorkspaceOwner>>>,
    closing: Arc<AtomicBool>,
}

impl WorkspaceOwnership {
    fn new(worker: LegacyWorker) -> Self {
        Self {
            owner: Arc::new(tokio::sync::Mutex::new(Some(WorkspaceOwner::Legacy(Some(
                worker,
            ))))),
            closing: Arc::default(),
        }
    }

    #[cfg(test)]
    fn transfer(
        &self,
        runtime: &tokio::runtime::Handle,
        commands: Sender,
        dispatch: account_dispatch::Handle,
        epoch: u64,
    ) -> tokio::sync::oneshot::Receiver<Handoff> {
        self.transfer_checked(runtime, commands, dispatch, epoch, None)
    }

    fn transfer_checked(
        &self,
        runtime: &tokio::runtime::Handle,
        commands: Sender,
        dispatch: account_dispatch::Handle,
        epoch: u64,
        startup: Option<Arc<local_state::SessionIndex>>,
    ) -> tokio::sync::oneshot::Receiver<Handoff> {
        let (reply, result) = tokio::sync::oneshot::channel();
        let ownership = self.clone();
        runtime.spawn(async move {
            // The UI can drop the reply. The joined controller and its writer
            // stay with this task until the outcome is stored for shutdown.
            let mut owner = ownership.owner.lock().await;
            if ownership.closing.load(Ordering::Acquire) {
                let _ = reply.send(Handoff::Unconfirmed);
                return;
            }
            let Some(WorkspaceOwner::Legacy(legacy)) = owner.as_mut() else {
                let _ = reply.send(Handoff::Unconfirmed);
                return;
            };
            if legacy.is_none() {
                let _ = reply.send(Handoff::Unconfirmed);
                return;
            }
            let outcome = match reserve_workspace_transfer(
                &commands,
                &dispatch,
                epoch,
                startup.clone(),
            )
            .await
            {
                Ok(Some(reservation)) => {
                    let worker = legacy.take().expect("transfer still owns the legacy join");
                    adopt_workspace_owner(reservation, worker, startup).await
                }
                Ok(None) => Ok(OwnerTransfer::SessionOnly),
                Err(error) => Err(error),
            };
            let handoff = match outcome {
                Ok(OwnerTransfer::Adopted(activation)) => {
                    *owner = Some(WorkspaceOwner::Managed(dispatch));
                    Handoff::Adopted(activation)
                }
                Ok(OwnerTransfer::SessionOnly) | Err(OwnerTransferError::SourceRetained) => {
                    Handoff::Legacy
                }
                Err(OwnerTransferError::CatalogUnavailable) => Handoff::RetryCatalog,
                Err(OwnerTransferError::SelectionChanged) => {
                    *owner = Some(WorkspaceOwner::Managed(dispatch));
                    Handoff::Vacant
                }
                Err(OwnerTransferError::DispatcherRetained(_)) => {
                    *owner = Some(WorkspaceOwner::Managed(dispatch));
                    Handoff::Unconfirmed
                }
                Err(OwnerTransferError::Unadopted(retained)) => {
                    *owner = Some(WorkspaceOwner::Retained(retained));
                    Handoff::Unconfirmed
                }
                Err(OwnerTransferError::Unconfirmed) => {
                    if legacy.is_none() {
                        *owner = Some(WorkspaceOwner::Managed(dispatch));
                    }
                    Handoff::Unconfirmed
                }
            };
            let _ = reply.send(handoff);
        });
        result
    }

    async fn take_for_shutdown(&self) -> WorkspaceOwner {
        self.closing.store(true, Ordering::Release);
        self.owner
            .lock()
            .await
            .take()
            .unwrap_or(WorkspaceOwner::Unconfirmed)
    }

    async fn prepare_shutdown(&self, commands: &Sender) -> Result<(), shutdown::DrainError> {
        use controller::runtime::{TransferredOwner, WorkerExit};
        use draft_io::ExitMode;
        use shutdown::DrainError;

        self.closing.store(true, Ordering::Release);
        let mut ownership = self.owner.lock().await;
        let Some(owner) = ownership.as_mut() else {
            return Err(DrainError::Unconfirmed);
        };
        if let WorkspaceOwner::Legacy(worker) = owner {
            if !commands.is_closed() {
                return Ok(());
            }
            let worker = worker.take().ok_or(DrainError::Unconfirmed)?;
            *owner = match worker.await {
                Ok(Some(owner)) => WorkspaceOwner::Retained(Box::new(owner)),
                Ok(None) => WorkspaceOwner::Unconfirmed,
                Err(error) => {
                    *owner = WorkspaceOwner::Unconfirmed;
                    return Err(DrainError::Join(error));
                }
            };
        }
        match owner {
            WorkspaceOwner::Managed(dispatch) => {
                if !dispatch.stop(ExitMode::Save).await {
                    return Err(DrainError::Unconfirmed);
                }
            }
            WorkspaceOwner::Retained(_) => {
                let WorkspaceOwner::Retained(owner) =
                    std::mem::replace(owner, WorkspaceOwner::Unconfirmed)
                else {
                    unreachable!();
                };
                let TransferredOwner { identity, worker } = *owner;
                match worker.finish(ExitMode::Save).await {
                    WorkerExit::Stopped(true) => {}
                    WorkerExit::Stopped(false) => return Err(DrainError::Unconfirmed),
                    WorkerExit::DraftsHeld(worker) => {
                        *ownership = Some(WorkspaceOwner::Retained(Box::new(TransferredOwner {
                            identity,
                            worker,
                        })));
                        return Err(DrainError::Unconfirmed);
                    }
                }
            }
            WorkspaceOwner::Drained => return Ok(()),
            _ => return Err(DrainError::Unconfirmed),
        }
        *ownership = Some(WorkspaceOwner::Drained);
        Ok(())
    }
}

async fn finish_transferred(
    owner: Box<controller::runtime::TransferredOwner>,
) -> Result<(), shutdown::DrainError> {
    match owner.worker.finish(draft_io::ExitMode::Save).await {
        controller::runtime::WorkerExit::Stopped(true) => Ok(()),
        _ => Err(shutdown::DrainError::Unconfirmed),
    }
}

fn finish_legacy_owner(
    ui: &Postroom,
    state: &Ui,
    commands: &Sender,
    exit_check: &shutdown::ExitCheck,
    runtime: &tokio::runtime::Handle,
    worker: LegacyWorker,
) -> Result<(), shutdown::DrainError> {
    {
        let state = state.lock().unwrap();
        state.draft_display.stop(&state.pending);
    }
    let checked = (!commands.is_closed()).then(|| exit_check.before_stop(ui, commands));
    let sent = checked.as_ref().is_some_and(|checked| {
        let mode = checked
            .as_ref()
            .copied()
            .unwrap_or(draft_io::ExitMode::Save);
        commands.send(Command::Shutdown(mode)).is_ok()
    });
    if let Some(owner) = runtime
        .block_on(worker)
        .map_err(shutdown::DrainError::Join)?
    {
        return runtime.block_on(finish_transferred(Box::new(owner)));
    }
    checked.ok_or(shutdown::DrainError::Unconfirmed)??;
    sent.then_some(()).ok_or(shutdown::DrainError::Unconfirmed)
}

fn action_client(
    window: &Postroom,
    slot: ClientSlot,
    commands: Sender,
) -> impl Fn() -> Option<(mm_client::Client, u64)> + 'static {
    let window = window.as_weak();
    move || {
        let (client, epoch) = slot.lock().unwrap().clone()?;
        if window.upgrade()?.get_account_add_open() {
            return None;
        }
        let commands = commands.clone();
        // Send the evidence from the membership GET itself. Waiting for the
        // search, another room, or the originating popup can lose the denial.
        let client = client.on_missing_membership(move |room| {
            let _ = commands.send(Command::MissingMembership {
                epoch,
                // Global results and saved posts can come from a different team.
                team: None,
                room: room.into(),
            });
        });
        Some((client, epoch))
    }
}

fn startup_handoff_ready(view: &Snapshot, preview: bool) -> bool {
    view.signed_in
        && !view.busy
        && (preview
            || (view.resumed_remembered.is_some()
                && login_form::handoff_installation(&view.server)))
}

#[cfg(test)]
async fn startup_handoff_allowed(view: &Snapshot, preview: bool) -> bool {
    startup_handoff_selection(view, preview)
        .await
        .is_ok_and(|admission| admission.is_some())
}

enum StartupAdmission {
    Preview,
    Remembered(Arc<local_state::SessionIndex>),
}

async fn startup_handoff_selection(
    view: &Snapshot,
    preview: bool,
) -> Result<Option<StartupAdmission>, ()> {
    if !startup_handoff_ready(view, preview) {
        return Ok(None);
    }
    if preview {
        return Ok(Some(StartupAdmission::Preview));
    }

    // Keep unsupported catalogs on the existing route. Handoff still requires
    // the same selected generation and exact confirmed installation.
    #[cfg(not(test))]
    let loaded = tokio::task::spawn_blocking(accounts::startup_rows)
        .await
        .map_err(|_| ())?;
    #[cfg(test)]
    let loaded = accounts::startup_rows();
    let (index, rows) = loaded.map_err(|_| ())?;
    let Some(active) = index.active.as_ref() else {
        return Ok(None);
    };
    if view.resumed_remembered.as_ref() != Some(active) {
        return Ok(None);
    }
    let supported = match (index.profiles.as_slice(), rows.as_slice()) {
        ([_], [only]) => login_form::handoff_installation(only.row.server.as_str()),
        ([first, second], [left, right]) if first != second => {
            login_form::handoff_pair(left.row.server.as_str(), right.row.server.as_str())
        }
        _ => false,
    };
    let admitted = supported
        && rows.len() == index.profiles.len()
        && index
            .profiles
            .iter()
            .all(|handle| rows.iter().filter(|row| &row.handle == handle).count() == 1)
        && rows
            .iter()
            .any(|row| &row.handle == active && row.row.server.as_str() == view.server);
    Ok(admitted.then(|| StartupAdmission::Remembered(Arc::new(index))))
}

fn watch_startup_handoff_ui(
    ui: &Postroom,
    visibility: &Visibility,
) -> tokio::sync::watch::Receiver<u64> {
    let (wake, changes) = tokio::sync::watch::channel(0_u64);
    let opened = wake.clone();
    wire_accounts_read_visibility(ui, visibility, move || {
        opened.send_modify(|count| *count = count.wrapping_add(1));
    });
    ui.on_startup_handoff_ui_changed(move || {
        wake.send_modify(|_| {});
    });
    changes
}

async fn wait_for_startup_handoff<F, Check, Admission>(
    window: &slint::Weak<Postroom>,
    state: &Ui,
    epoch: u64,
    preview: bool,
    mut changes: tokio::sync::watch::Receiver<u64>,
    check_catalog: Check,
) -> Option<(Postroom, Admission)>
where
    Check: Fn(Arc<Snapshot>) -> F,
    F: Future<Output = Result<Option<Admission>, ()>>,
{
    let mut retry_after = None;
    loop {
        // Read the live blocker after acknowledging earlier wakeups. A change
        // between this read and changed().await remains visible to the waiter.
        let opened = *changes.borrow_and_update();
        let view = state.lock().unwrap().view.clone();
        if view.epoch != epoch || !startup_handoff_ready(&view, preview) {
            return None;
        }
        let ui = window.upgrade()?;
        if !preview && (ui.get_startup_handoff_blocked() || retry_after == Some(opened)) {
            drop(ui);
            changes.changed().await.ok()?;
            continue;
        }
        drop(ui);

        let result = check_catalog(view).await;
        let view = state.lock().unwrap().view.clone();
        if view.epoch != epoch || !startup_handoff_ready(&view, preview) {
            return None;
        }
        let admission = match result {
            Ok(admission) => admission?,
            Err(()) if !preview => {
                // Only opening Accounts arms another read. Modal changes wake
                // the waiter so it can also wait for the panel to close.
                retry_after = Some(opened);
                continue;
            }
            Err(()) => return None,
        };
        let ui = window.upgrade()?;
        if preview || !ui.get_startup_handoff_blocked() {
            return Some((ui, admission));
        }
        // A modal opened during the catalog read. Check the catalog again
        // after it closes, before freezing any input or reserving a worker.
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(target_os = "macos")]
    shutdown::initialize_application();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    #[cfg(target_os = "macos")]
    let window_state = Rc::new(window_state::WindowState::load(&runtime));
    let ui = Postroom::new()?;
    let appearance_writer = appearance::wire(&ui, runtime.handle());
    rich_body::wire(&ui);
    ui.set_teams(ModelRc::new(VecModel::<TeamRow>::default()));
    ui.set_rooms(ModelRc::new(VecModel::<RoomRow>::default()));
    ui.on_filter_rooms(filter_rooms);
    ui.set_posts(ModelRc::new(VecModel::<PostRow>::default()));
    ui.set_replies(ModelRc::new(VecModel::<PostRow>::default()));

    let state = Ui::default();
    wire_sidebar_activity(&ui, &state);
    let ports = controller::runtime::ForegroundPorts {
        draft_display: state.lock().unwrap().draft_display.clone(),
        ..Default::default()
    };
    let slot = ports.slot.clone();
    let visibility = ports.visibility.clone();
    let posting_visibility = ports.posting_visibility.clone();
    let navigation = ports.navigation.clone();
    let (commands, receiver) = mpsc::unbounded_channel();
    login_form::wire_legacy(&ui, &state, &commands);
    wire_workspace(&ui, runtime.handle(), &state, &ports, &commands);
    let (notification_events, notification_receiver) = mpsc::channel(32);
    let alerts = Rc::new(notifications::wire(
        &ui,
        &state,
        &slot,
        &commands,
        &navigation,
        runtime.handle().clone(),
        notification_receiver,
    ));
    let shutdown = Rc::new(shutdown::Shutdown::default());
    let exit_check = shutdown::ExitCheck::wire(
        &shutdown,
        &ui,
        state.clone(),
        commands.clone(),
        runtime.handle().clone(),
    );
    #[cfg(target_os = "macos")]
    let file_drop = media::FileDrop::new(&ui, &state, &commands, &navigation);
    let reader_route = ReaderRoute::default();
    reader_route.bind(Some(ReaderTarget::new(&state, &ports, || true)));
    let reader = track_visibility(
        &ui,
        &reader_route,
        #[cfg(target_os = "macos")]
        file_drop.clone(),
        #[cfg(target_os = "macos")]
        window_state.clone(),
        #[cfg(target_os = "macos")]
        shutdown.clone(),
    );

    let ui_weak = ui.as_weak();
    let preview_handoff = std::env::args_os().any(|arg| arg == "--verify-owner-handoff");
    let startup_ui = watch_startup_handoff_ui(&ui, &visibility);
    let (ready, resume_ready) = tokio::sync::oneshot::channel();
    let mut ready = Some(ready);
    let draft_display = ports.draft_display.clone();
    let worker = runtime.spawn(controller::run(
        receiver,
        {
            let state = state.clone();
            let navigation = navigation.clone();
            let visibility = visibility.clone();
            move |view| {
                let state = state.clone();
                let navigation = navigation.clone();
                let visibility = visibility.clone();
                let ready = if startup_handoff_ready(&view, preview_handoff) {
                    ready.take()
                } else {
                    None
                };
                let _ = ui_weak.upgrade_in_event_loop(move |ui| {
                    render(&ui, &state, &navigation, &visibility, view);
                    if let Some(ready) = ready {
                        let _ = ready.send(state.lock().unwrap().view.epoch);
                    }
                });
            }
        },
        slot,
        navigation,
        visibility,
        posting_visibility,
        draft_display,
        notification_events,
    ));
    let ownership = WorkspaceOwnership::new(worker);
    {
        let (window, runtime, ownership) =
            (ui.as_weak(), runtime.handle().clone(), ownership.clone());
        let (state, commands, shutdown) = (state.clone(), commands.clone(), shutdown.clone());
        let routes = WorkspaceRoutes {
            reader: reader_route.clone(),
            alerts: Some(alerts.clone()),
        };
        #[cfg(target_os = "macos")]
        let file_drop = file_drop.clone();
        let _ = slint::spawn_local(async move {
            let Ok(epoch) = resume_ready.await else {
                return;
            };
            let mut startup_ui = startup_ui;
            let mut retry_selection = None;
            loop {
                let handle = &runtime;
                let Some((ui, admission)) = wait_for_startup_handoff(
                    &window,
                    &state,
                    epoch,
                    preview_handoff,
                    startup_ui.clone(),
                    |view| async move {
                        handle
                            .spawn(async move {
                                startup_handoff_selection(&view, preview_handoff).await
                            })
                            .await
                            .map_err(|_| ())?
                    },
                )
                .await
                else {
                    return;
                };
                let index = match &admission {
                    StartupAdmission::Remembered(index) => Some(index.clone()),
                    StartupAdmission::Preview => None,
                };
                if retry_selection.as_deref().is_some_and(|expected| {
                    index.as_deref().is_none_or(|current| {
                        !controller::same_startup_selection(expected, current)
                    })
                }) {
                    return;
                }
                let opened = *startup_ui.borrow();
                let retry = verify_workspace_handoff(
                    &ui,
                    &runtime,
                    &ownership,
                    &state,
                    &commands,
                    &ports,
                    shutdown.clone(),
                    routes.clone(),
                    epoch,
                    admission,
                    #[cfg(target_os = "macos")]
                    &file_drop,
                )
                .await;

                drop(ui);
                if !retry {
                    return;
                }
                retry_selection = index;
                if startup_ui.wait_for(|count| *count != opened).await.is_err() {
                    return;
                }
            }
        });
    }
    let _ = commands.send(Command::Resume);
    let handle = runtime.handle().clone();
    shutdown.prepare_finish({
        let (handle, ownership, commands) = (handle.clone(), ownership.clone(), commands.clone());
        move || handle.block_on(ownership.prepare_shutdown(&commands))
    });
    shutdown.install(move |ui, managed| {
        retained_drafts::invalidate(ui);
        ui.global::<Availability>().invoke_close();
        appearance::close_writer(ui);
        #[cfg(target_os = "macos")]
        window_state.save(&handle);
        alerts.shutdown();
        let controller = match handle.block_on(ownership.take_for_shutdown()) {
            WorkspaceOwner::Legacy(Some(worker)) => {
                finish_legacy_owner(ui, &state, &commands, &exit_check, &handle, worker)
            }
            WorkspaceOwner::Managed(_) if managed => Ok(()),
            WorkspaceOwner::Drained => Ok(()),
            _ => Err(shutdown::DrainError::Unconfirmed),
        };
        let appearance = handle
            .block_on(appearance_writer)
            .map_err(shutdown::DrainError::Join);
        controller.and(appearance)
    });
    #[cfg(target_os = "macos")]
    shutdown::bind_dock_quit(&ui);
    let result = ui.run();
    reader.stop();
    #[cfg(target_os = "macos")]
    file_drop.unbind();
    shutdown.finish_after_event_loop(&ui);
    ADDONS.with(|addons| addons.take());
    // The controller has drained its jobs, waited for local data and given
    // cancelled saves a cleanup window. A stalled external volume can still
    // have a write in the kernel. Do not wait indefinitely on runtime drop.
    runtime.shutdown_timeout(Duration::ZERO);
    shutdown.result()?;
    result?;
    Ok(())
}

fn wire_workspace(
    ui: &Postroom,
    runtime: &tokio::runtime::Handle,
    state: &Ui,
    ports: &controller::runtime::ForegroundPorts,
    commands: &Sender,
) {
    let controller::runtime::ForegroundPorts {
        slot,
        navigation,
        visibility,
        posting_visibility,
        ..
    } = ports;
    wire_accounts_read_visibility(ui, visibility, || {});
    media::wire_preview(
        ui,
        runtime.clone(),
        state.clone(),
        slot.clone(),
        navigation.clone(),
        commands.clone(),
    );
    let current_client = {
        let slot = slot.clone();
        let state = state.clone();
        move || {
            (!state.lock().unwrap().adding_account.load(Ordering::Acquire))
                .then(|| slot.lock().unwrap().clone())
                .flatten()
        }
    };
    presence::wire(ui, runtime.clone(), slot.clone(), {
        let state = state.clone();
        move || {
            let state = state.lock().unwrap();
            (state.view.signed_in && !state.adding_account.load(Ordering::Acquire))
                .then_some(state.view.epoch)
        }
    });
    let actions = post_actions::wire_actions(
        ui,
        runtime.clone(),
        action_client(ui, slot.clone(), commands.clone()),
        {
            let state = state.clone();
            let commands = commands.clone();
            let navigation = navigation.clone();
            let window = ui.as_weak();
            move |id| {
                if let Some(ui) = window.upgrade() {
                    open_action_result(&ui, &state, &commands, &navigation, id);
                }
            }
        },
        {
            let commands = commands.clone();
            move |epoch, change| {
                let _ = commands.send(Command::PostChanged(epoch, change));
            }
        },
        {
            let commands = commands.clone();
            move |epoch, error| {
                let _ = commands.send(Command::Notice(epoch, error));
            }
        },
    );
    ui.global::<PostActions>().on_mark_unread({
        let (state, commands) = (state.clone(), commands.clone());
        move |post| {
            let state = state.lock().unwrap();
            if let Some(room) = state.view.selection.room.as_ref() {
                let _ = commands.send(Command::MarkUnread(
                    state.view.epoch,
                    room.clone(),
                    post.into(),
                ));
            }
        }
    });
    ui.on_open_web_workspace({
        let client_slot = slot.clone();
        let state = state.clone();
        let weak = ui.as_weak();
        move || {
            let Some((client, epoch)) = client_slot.lock().unwrap().clone() else {
                return;
            };
            let target = {
                let state = state.lock().unwrap();
                let view = &state.view;
                if !view.signed_in
                    || view.epoch != epoch
                    || state.adding_account.load(Ordering::Acquire)
                {
                    return;
                }
                let post = view
                    .selection
                    .root
                    .as_deref()
                    .or_else(|| view.posts.last().map(|p| p.id.as_str()));
                match post {
                    Some(id) => client.post_permalink(id),
                    None => Ok(client.server().to_owned()),
                }
            };
            if let Some(ui) = weak.upgrade() {
                match target {
                    Ok(url) => ui.global::<PostLinks>().invoke_open(url.into()),
                    Err(_) => {
                        ui.set_error_text("Could not open this conversation in the browser.".into())
                    }
                }
            }
        }
    });
    let threads = thread_inbox::wire(ui, runtime.clone(), current_client.clone(), {
        let (state, commands, navigation) = (state.clone(), commands.clone(), navigation.clone());
        let window = ui.as_weak();
        move |id| {
            let state = state.lock().unwrap();
            if state.adding_account.load(Ordering::Acquire) {
                return;
            }
            let epoch = state.view.epoch;
            let source = state.view.selection.clone();
            drop(state);
            let intent = next_ui_navigation(&window, &navigation);
            let _ = commands.send(Command::OpenFollowedThread {
                epoch,
                intent,
                source,
                root: id,
            });
        }
    });
    composer::wire(ui, runtime.clone(), slot.clone(), state.clone());
    let reactions = reactions::wire_reactions(ui, runtime.clone(), current_client);
    let reaction_commands = commands.clone();
    reactions.on_confirmed_emoji(move |epoch, post, glyph| {
        let _ = reaction_commands.send(Command::ReactionEmojiUsed(epoch, post, glyph));
    });
    ADDONS.with(|addons| {
        addons.replace(Some(Addons {
            actions,
            reactions,
            threads,
        }))
    });
    quick_switch::wire(ui);
    wire_callbacks(ui, state, commands, navigation, visibility);
    posting_access::wire(ui, state, commands, posting_visibility);
    navigation_history::wire(ui, state, commands, navigation);
    drafts_panel::wire(ui, state, commands);
    ui.global::<RetainedDrafts>().set_restore_mode(true);
    retained_drafts::wire(ui, state, commands, navigation);
    channel_directory::wire(ui, state, commands);
    sidebar_categories::wire(ui, state, commands);
    #[cfg(target_os = "linux")]
    file_portal::wire(ui, state, commands, visibility, navigation, runtime.clone());
    #[cfg(not(target_os = "linux"))]
    wire_files(ui, state, commands, visibility, navigation);
    #[cfg(target_os = "macos")]
    media::wire_paste(ui, state, commands, navigation);
}

struct WorkspaceVisit {
    activation: account_runtime::Activation,
    ports: controller::runtime::ForegroundPorts,
    remembered: Option<local_state::SessionHandle>,
}

impl From<account_dispatch::Foreground> for WorkspaceVisit {
    fn from(visit: account_dispatch::Foreground) -> Self {
        Self {
            activation: visit.activation,
            ports: visit.ports,
            remembered: Some(visit.handle),
        }
    }
}

impl From<account_dispatch::SessionOnlyVisit> for WorkspaceVisit {
    fn from(visit: account_dispatch::SessionOnlyVisit) -> Self {
        Self {
            activation: visit.activation,
            ports: visit.ports,
            remembered: None,
        }
    }
}

struct ManagedWorkspace {
    foreground: WorkspaceVisit,
    state: Ui,
}

impl ManagedWorkspace {
    fn attach(
        ui: &Postroom,
        runtime: &tokio::runtime::Handle,
        dispatch: &account_dispatch::Handle,
        foreground: WorkspaceVisit,
        adding_account: Arc<AtomicBool>,
        #[cfg(target_os = "macos")] file_drop: &media::FileDrop,
    ) -> Option<Self> {
        if !dispatch.is_foreground(&foreground.activation) {
            return None;
        }
        let state = Arc::new(Mutex::new(UiState {
            draft_display: foreground.ports.draft_display.clone(),
            adding_account: adding_account.clone(),
            ..Default::default()
        }));
        let (commands, mut receive) = mpsc::unbounded_channel();
        let router = dispatch.clone();
        let activation = foreground.activation.clone();
        let edit_state = state.clone();
        runtime.spawn(async move {
            while let Some(command) = receive.recv().await {
                match command {
                    Command::PostChanged(..)
                    | Command::MissingMembership { .. }
                    | Command::ReactionEmojiUsed(..) => {
                        router.accepted(activation.worker_id().clone(), command);
                    }
                    Command::CheckDrafts(reply) => {
                        let _ = reply.send(router.check_drafts().await);
                    }
                    Command::Edit(epoch, destination, draft) => {
                        let mut state = edit_state.lock().unwrap();
                        if !adding_account.load(Ordering::Acquire)
                            && state.view.epoch == epoch
                            && state.pending.contains_key(&destination)
                        {
                            queue_managed_edit(
                                &router,
                                &activation,
                                &mut state.forwarded_edits,
                                epoch,
                                &destination,
                                &draft,
                            );
                        }
                    }
                    _ => {
                        if !adding_account.load(Ordering::Acquire) {
                            router.foreground(&activation, command);
                        }
                    }
                }
            }
        });
        wire_workspace(ui, runtime, &state, &foreground.ports, &commands);
        wire_sidebar_activity(ui, &state);
        #[cfg(target_os = "macos")]
        {
            let dispatch = dispatch.clone();
            let activation = foreground.activation.clone();
            file_drop.bind_foreground(&state, &commands, &foreground.ports.navigation, move || {
                dispatch.is_foreground(&activation)
            });
        }
        Some(Self { foreground, state })
    }

    fn render(
        &self,
        ui: &Postroom,
        dispatch: &account_dispatch::Handle,
        activation: &account_runtime::Activation,
        view: Arc<Snapshot>,
    ) {
        if &self.foreground.activation == activation && dispatch.is_foreground(activation) {
            // A navigation in progress can keep the previous frame visible
            // even after the worker starts withholding its workspace.
            if !workspace_ready_for_account_add(&view) {
                ui.global::<Accounts>().set_workspace_ready(false);
            }
            let ports = &self.foreground.ports;
            render(ui, &self.state, &ports.navigation, &ports.visibility, view);
        }
    }

    fn switch(
        &self,
        ui: &Postroom,
        dispatch: &account_dispatch::Handle,
        scope: account_dispatch::ExitScope,
        request: account_dispatch::Selection,
        alerts: Option<&notifications::Alerts>,
    ) -> bool {
        let activation = &self.foreground.activation;
        if self.foreground.remembered.is_none()
            || request.foreground.as_ref() != Some(activation)
            || dispatch.exit_scope(Some(activation)) != Some(scope)
        {
            return false;
        }
        let mut state = self.state.lock().unwrap();
        if state.switching_account || !state.view.signed_in {
            return false;
        }
        // The dispatcher sends Deactivate on the same worker queue. Flush
        // the latest pending revisions directly, before requesting a switch.
        for (destination, draft) in &state.pending {
            let edit = Command::Edit(state.view.epoch, destination.clone(), draft.clone());
            if !dispatch.foreground(activation, edit) {
                return false;
            }
        }
        state.switching_account = true;
        drop(state);
        self.clear_visibility();
        if let Some(alerts) = alerts {
            alerts.invalidate_before_switch(ui);
        }
        if dispatch.switch_scoped(scope, request).is_none() {
            self.finish_switch(ui, alerts);
            return false;
        }
        #[cfg(target_os = "macos")]
        ui.invoke_cancel_file_drop();
        ui.set_busy(true);
        true
    }

    fn clear_visibility(&self) {
        *self.foreground.ports.visibility.lock().unwrap() = None;
        self.foreground.ports.posting_visibility.clear();
    }

    fn exit_owner(
        &self,
    ) -> (
        &Ui,
        &account_runtime::Activation,
        &controller::runtime::ForegroundPorts,
    ) {
        (
            &self.state,
            &self.foreground.activation,
            &self.foreground.ports,
        )
    }

    fn detach(self, ui: &Postroom) {
        self.clear_visibility();
        retire_workspace(ui, &self.state, &self.foreground.ports);
    }

    fn finish_switch(&self, ui: &Postroom, alerts: Option<&notifications::Alerts>) {
        let unblock = || {
            let mut state = self.state.lock().unwrap();
            state.switching_account = false;
            let busy = state.view.busy;
            let available = !busy && !state.adding_account.load(Ordering::Acquire);
            drop(state);
            ui.set_busy(busy);
            available
        };
        if let Some(alerts) = alerts {
            alerts.resume_after(&self.foreground.activation, unblock);
        } else {
            unblock();
        }
    }
}

#[cfg(test)]
thread_local! {
    static BEFORE_MANAGED_VACANCY: RefCell<Option<fn(&Postroom)>> = const { RefCell::new(None) };
}

fn retire_workspace(ui: &Postroom, state: &Ui, ports: &controller::runtime::ForegroundPorts) {
    let epoch = {
        let mut state = state.lock().unwrap();
        state.switching_account = true;
        state
            .view
            .epoch
            .checked_add(1)
            .expect("workspace epoch exhausted")
    };
    // Clear the outgoing window before binding a fresh activation.
    render(
        ui,
        state,
        &ports.navigation,
        &ports.visibility,
        Arc::new(Snapshot {
            epoch,
            intent: ports.navigation.load(Ordering::Acquire),
            ..Default::default()
        }),
    );
}

type AccountProjection =
    accounts::Projection<local_state::SessionHandle, account_runtime::Activation>;

#[derive(Clone)]
struct WorkspaceRoutes {
    reader: ReaderRoute,
    alerts: Option<Rc<notifications::Alerts>>,
}

#[cfg(test)]
impl From<ReaderRoute> for WorkspaceRoutes {
    fn from(reader: ReaderRoute) -> Self {
        Self {
            reader,
            alerts: None,
        }
    }
}

#[derive(Default)]
struct ManagedAccounts {
    reader_route: ReaderRoute,
    alerts: Option<Rc<notifications::Alerts>>,
    projection: Rc<RefCell<AccountProjection>>,
    publication: Cell<u64>,
    login: Rc<RefCell<login_form::ManagedForm>>,
    // Pin the pair from an Add or the first verified two-profile frame.
    expected_pair: RefCell<Option<[local_state::SessionHandle; 2]>>,
    add_offer: RefCell<Option<AddOffer>>,
    recover_startup_selection: Cell<bool>,
    #[cfg(test)]
    refresh_gate: RefCell<Option<Box<AccountsRefreshGate>>>,
}

#[cfg(test)]
type AccountsRefreshGate = dyn Fn(&AccountsRefresh) -> Option<tokio::sync::oneshot::Receiver<()>>;

#[derive(Clone, PartialEq, Eq)]
struct AddOffer {
    source: account_runtime::Activation,
    scope: account_dispatch::ExitScope,
    handle: local_state::SessionHandle,
    revision: u64,
}

#[derive(Clone)]
struct AccountsRefresh {
    publication: u64,
    scope: account_dispatch::ExitScope,
    activation: Option<account_runtime::Activation>,
    active: Option<local_state::SessionHandle>,
    verified_name: Option<String>,
    expected_pair: Option<[local_state::SessionHandle; 2]>,
    recover_startup_selection: bool,
}

struct RefreshedAccounts {
    index: local_state::SessionIndex,
    rows: Vec<accounts::Account<local_state::SessionHandle>>,
    switchable_pair: Option<[local_state::SessionHandle; 2]>,
    can_add: bool,
    can_restore: bool,
    incomplete: bool,
}

impl AccountsRefresh {
    async fn read(self) -> (Self, Option<RefreshedAccounts>) {
        #[cfg(not(test))]
        let loaded = tokio::task::spawn_blocking(accounts::remembered_rows)
            .await
            .ok()
            .and_then(Result::ok);
        // Tests drive this method inside the fixture's scoped task.
        #[cfg(test)]
        let loaded = accounts::remembered_rows().ok();
        let result = if let Some((index, rows)) = loaded {
            Some(self.verify_rows(index, rows).await)
        } else {
            None
        };
        (self, result)
    }

    async fn verify_rows(
        &self,
        index: local_state::SessionIndex,
        mut rows: Vec<accounts::Account<local_state::SessionHandle>>,
    ) -> RefreshedAccounts {
        let incomplete = rows.len() != index.profiles.len();
        // A failed startup transfer leaves a safe, vacant dispatcher. Offer
        // only the catalog's selected row, using the normal verified Switch.
        let can_restore = self.recover_startup_selection
            && self.activation.is_none()
            && matches!(index.profiles.as_slice(), [_] | [_, _])
            && rows.len() == index.profiles.len()
            && match rows.as_slice() {
                [only] => login_form::handoff_installation(only.row.server.as_str()),
                [left, right] => {
                    login_form::handoff_pair(left.row.server.as_str(), right.row.server.as_str())
                }
                _ => false,
            }
            && index.active.as_ref().is_some_and(|handle| {
                index.profiles.contains(handle) && rows.iter().any(|row| &row.handle == handle)
            });
        if can_restore {
            rows.retain(|row| Some(&row.handle) == index.active.as_ref());
        }
        let mut switchable_pair = None;
        if self.active.is_some() && self.active != index.active {
            rows.clear();
        } else if incomplete && self.active.is_some() {
            for row in &mut rows {
                if Some(&row.handle) != self.active.as_ref() {
                    row.row.state = "unavailable".into();
                }
            }
        } else if let Some(active) = self.active.as_ref()
            && let [first, second] = index.profiles.as_slice()
            && self
                .expected_pair
                .as_ref()
                .is_none_or(|pair| pair.contains(first) && pair.contains(second))
            && accounts::verify_handoff_pair(&index, &mut rows, active).await
        {
            switchable_pair = Some([first.clone(), second.clone()]);
        }
        let can_add = if let (Some(active), [only], [row]) = (
            self.active.as_ref(),
            index.profiles.as_slice(),
            rows.as_slice(),
        ) && self.expected_pair.is_none()
            && active == only
            && &row.handle == active
            && index.active.as_ref() == Some(active)
            && login_form::handoff_installation(row.row.server.as_str())
        {
            matches!(
                account_dispatch::verify_remembered(
                    active.clone(), Some(active.clone()), index.active_revision
                ).await,
                Ok(Some(verified)) if &verified.target == active
            )
        } else {
            false
        };
        RefreshedAccounts {
            index,
            rows,
            switchable_pair,
            can_add,
            can_restore,
            incomplete,
        }
    }
}

impl ManagedAccounts {
    fn bind_notifications(
        &self,
        ui: &Postroom,
        dispatch: &account_dispatch::Handle,
        workspace: Option<&ManagedWorkspace>,
    ) {
        let Some(alerts) = &self.alerts else { return };
        let Some((workspace, events)) = workspace_notification_events(workspace, |activation| {
            dispatch.take_notifications(activation)
        }) else {
            alerts.unbind(ui);
            return;
        };
        let visit = &workspace.foreground;
        alerts.bind_managed(
            ui,
            &workspace.state,
            &visit.ports,
            dispatch,
            &visit.activation,
            events,
        );
    }

    fn set_busy(&self, ui: &Postroom) {
        self.publication.set(
            self.publication
                .get()
                .checked_add(1)
                .expect("account publications exhausted"),
        );
        self.add_offer.replace(None);
        ui.global::<Accounts>().set_can_add(false);
        ui.global::<Accounts>().set_recheck_available(false);
        self.projection.borrow_mut().set_busy(ui, true);
    }

    fn begin_refresh(
        &self,
        ui: &Postroom,
        dispatch: &account_dispatch::Handle,
        foreground: Option<&WorkspaceVisit>,
    ) -> Option<AccountsRefresh> {
        if foreground.is_some_and(|visit| visit.remembered.is_none()) {
            self.set_busy(ui);
            let accounts = ui.global::<Accounts>();
            accounts.set_rows(ModelRc::default());
            accounts.set_tabs(ModelRc::default());
            return None;
        }
        let activation = foreground.map(|visit| visit.activation.clone());
        let scope = dispatch.exit_scope(activation.as_ref())?;
        ui.set_login_catalog_pending(activation.is_none());
        ui.set_login_catalog_retry(false);
        let verified_name = foreground.and_then(|visit| {
            let slot = visit.ports.slot.lock().unwrap();
            slot.as_ref()
                .map(|(client, _)| client.me().username.clone())
        });
        self.set_busy(ui);
        Some(AccountsRefresh {
            publication: self.publication.get(),
            scope,
            activation,
            active: foreground.and_then(|visit| visit.remembered.clone()),
            verified_name,
            expected_pair: self.expected_pair.borrow().clone(),
            recover_startup_selection: self.recover_startup_selection.get(),
        })
    }

    fn refresh(
        self: &Rc<Self>,
        ui: &Postroom,
        runtime: &tokio::runtime::Handle,
        dispatch: &account_dispatch::Handle,
        foreground: Option<&WorkspaceVisit>,
    ) {
        let Some(refresh) = self.begin_refresh(ui, dispatch, foreground) else {
            return;
        };
        let (window, dispatch, list) = (ui.as_weak(), dispatch.clone(), self.clone());
        let failed_refresh = refresh.clone();
        #[cfg(not(test))]
        let rows = runtime.spawn(refresh.read());
        #[cfg(test)]
        let rows = {
            let _entered = runtime.enter();
            let gate = self
                .refresh_gate
                .borrow()
                .as_ref()
                .and_then(|gate| gate(&refresh));
            controller::spawn_with_test_catalog(async move {
                if let Some(release) = gate {
                    release.await.expect("Accounts refresh gate dropped");
                }
                refresh.read().await
            })
        };
        let _ = slint::spawn_local(async move {
            let (refresh, result) = rows.await.unwrap_or((failed_refresh, None));
            if let Some(ui) = window.upgrade() {
                list.publish_refresh(&ui, &dispatch, refresh, result);
            }
        });
    }

    fn publish_refresh(
        &self,
        ui: &Postroom,
        dispatch: &account_dispatch::Handle,
        refresh: AccountsRefresh,
        result: Option<RefreshedAccounts>,
    ) {
        if self.publication.get() != refresh.publication
            || dispatch.exit_scope(refresh.activation.as_ref()) != Some(refresh.scope)
        {
            return;
        }
        let Some(RefreshedAccounts {
            index,
            mut rows,
            switchable_pair,
            can_add,
            can_restore,
            incomplete,
        }) = result
        else {
            if !self.login.borrow().is_add() {
                self.login.borrow_mut().clear(ui);
            }
            if refresh.activation.is_none() {
                ui.set_login_catalog_pending(false);
                ui.set_login_catalog_retry(true);
                ui.set_error_text("Couldn’t load saved sign-ins.".into());
            }
            ui.global::<Accounts>().set_rows(ModelRc::default());
            ui.global::<Accounts>().set_tabs(ModelRc::default());
            ui.global::<Accounts>().set_busy(false);
            ui.global::<Accounts>()
                .set_recheck_available(refresh.active.is_some());
            return;
        };
        if can_restore {
            ui.set_error_text(
                "The saved sign-in changed. Open Accounts to restore your saved workspace.".into(),
            );
        }
        let switches_enabled = switchable_pair.is_some();
        if switches_enabled {
            self.expected_pair.replace(switchable_pair);
        }
        if let Some(name) = refresh.verified_name
            && let Some(row) = rows.iter_mut().find(|row| {
                Some(&row.handle) == refresh.active.as_ref()
                    && (!switches_enabled || row.row.state == "unavailable")
            })
        {
            row.row.login = name.as_str().into();
            row.row.label = name.into();
        }
        if refresh.activation.is_none() {
            self.login.borrow_mut().observe_vacant(
                ui,
                refresh.scope,
                index.active.clone(),
                index.active_revision,
                None,
            );
        }
        if can_add
            && let (Some(source), Some(handle)) =
                (refresh.activation.clone(), refresh.active.clone())
        {
            self.add_offer.replace(Some(AddOffer {
                source,
                scope: refresh.scope,
                handle,
                revision: index.active_revision,
            }));
            ui.global::<Accounts>().set_can_add(true);
        }
        let recheck = refresh.active.is_some()
            && (incomplete
                || rows
                    .iter()
                    .any(|account| account.row.state == "unavailable"));
        let vacant = refresh.activation.is_none();
        if self.projection.borrow_mut().publish(
            ui,
            accounts::Frame {
                publication: refresh.publication,
                scope: refresh.scope,
                revision: index.active_revision,
                selected: index.active,
                foreground: refresh.activation,
                active: refresh.active,
                busy: !switches_enabled && !can_restore,
                accounts: rows,
            },
        ) {
            ui.global::<Accounts>().set_recheck_available(recheck);
            if vacant {
                ui.set_login_catalog_pending(false);
                ui.set_login_catalog_retry(false);
            }
        }
    }
}

fn workspace_notification_events(
    workspace: Option<&ManagedWorkspace>,
    take: impl FnOnce(&account_runtime::Activation) -> Option<account_dispatch::NotificationReceiver>,
) -> Option<(&ManagedWorkspace, account_dispatch::NotificationReceiver)> {
    let workspace = workspace?;
    let events = take(&workspace.foreground.activation)?;
    Some((workspace, events))
}

fn accept_workspace_foreground(
    current: Option<&account_runtime::Activation>,
    next: Option<&account_runtime::Activation>,
    dispatcher_confirms: bool,
) -> bool {
    dispatcher_confirms && (next.is_none() || current != next)
}

fn apply_managed_event(
    ui: &Postroom,
    runtime: &tokio::runtime::Handle,
    dispatch: &account_dispatch::Handle,
    workspace: &mut Option<ManagedWorkspace>,
    shutdown: &shutdown::Shutdown,
    accounts: &Rc<ManagedAccounts>,
    event: account_dispatch::Event,
    #[cfg(target_os = "macos")] file_drop: &media::FileDrop,
) {
    let next: Option<WorkspaceVisit> = match event {
        account_dispatch::Event::Foreground(next) => next.map(Into::into),
        account_dispatch::Event::SessionOnly(visit) => Some(visit.into()),
        account_dispatch::Event::Snapshot(activation, snapshot) => {
            if let Some(active) = workspace.as_ref() {
                active.render(ui, dispatch, &activation, snapshot);
            }
            return;
        }
        account_dispatch::Event::Busy(busy) => {
            if busy {
                accounts.set_busy(ui);
            } else {
                if let Some(active) = workspace.as_ref() {
                    if dispatch.is_foreground(&active.foreground.activation) {
                        active.finish_switch(ui, accounts.alerts.as_deref());
                    }
                } else if !accounts.login.borrow().has_attempt() {
                    ui.set_busy(false);
                }
                accounts.refresh(
                    ui,
                    runtime,
                    dispatch,
                    workspace.as_ref().map(|active| &active.foreground),
                );
            }
            return;
        }
        account_dispatch::Event::Failed(error) => {
            ui.set_error_text(error.into());
            return;
        }
    };
    let activation = next.as_ref().map(|visit| &visit.activation);
    if !accept_workspace_foreground(
        workspace
            .as_ref()
            .map(|active| &active.foreground.activation),
        activation,
        dispatch.exit_scope(activation).is_some(),
    ) {
        return;
    }
    ui.set_login_catalog_pending(next.is_none());
    ui.set_login_catalog_retry(false);
    #[cfg(target_os = "macos")]
    file_drop.unbind();
    #[cfg(test)]
    if next.is_none() && workspace.is_some() {
        BEFORE_MANAGED_VACANCY.with(|hook| {
            let callback = hook.borrow_mut().take();
            if let Some(callback) = callback {
                callback(ui);
            }
        });
    }
    if let Some(previous) = workspace.take() {
        previous.detach(ui);
    }
    *workspace = next.and_then(|visit| {
        ManagedWorkspace::attach(
            ui,
            runtime,
            dispatch,
            visit,
            accounts.login.borrow().add_gate(),
            #[cfg(target_os = "macos")]
            file_drop,
        )
    });
    if workspace.is_some() {
        accounts.recover_startup_selection.set(false);
    }
    accounts
        .reader_route
        .bind_managed(dispatch, workspace.as_ref());
    accounts.bind_notifications(ui, dispatch, workspace.as_ref());
    {
        let visit = workspace.as_ref().map(|active| {
            (
                &active.foreground.activation,
                active.foreground.remembered.as_ref(),
            )
        });
        let mut login = accounts.login.borrow_mut();
        match login.observe_add_foreground(ui, dispatch, visit) {
            login_form::AddForeground::Unrelated => login.clear(ui),
            login_form::AddForeground::Handled => {}
            login_form::AddForeground::Added(pair) => {
                accounts.expected_pair.replace(Some(pair));
            }
        }
    }
    shutdown::wire_managed_exit(
        shutdown,
        ui,
        workspace.as_ref().map(ManagedWorkspace::exit_owner),
        dispatch,
        runtime,
    );
    accounts.refresh(
        ui,
        runtime,
        dispatch,
        workspace.as_ref().map(|active| &active.foreground),
    );
    if workspace.is_none() {
        ui.set_busy(false);
    }
}

async fn verify_workspace_handoff(
    ui: &Postroom,
    runtime: &tokio::runtime::Handle,
    ownership: &WorkspaceOwnership,
    state: &Ui,
    commands: &Sender,
    ports: &controller::runtime::ForegroundPorts,
    shutdown: Rc<shutdown::Shutdown>,
    routes: impl Into<WorkspaceRoutes>,
    epoch: u64,
    admission: StartupAdmission,
    #[cfg(target_os = "macos")] file_drop: &media::FileDrop,
) -> bool {
    {
        let mut current = state.lock().unwrap();
        if !current.view.signed_in || current.view.epoch != epoch || current.switching_account {
            return false;
        }
        for (destination, draft) in &current.pending {
            if commands
                .send(Command::Edit(epoch, destination.clone(), draft.clone()))
                .is_err()
            {
                return false;
            }
        }
        current.switching_account = true;
    }
    *ports.visibility.lock().unwrap() = None;
    ports.posting_visibility.clear();
    #[cfg(target_os = "macos")]
    ui.invoke_cancel_file_drop();
    ui.set_busy(true);

    let (dispatch, events, _task) = {
        let _entered = runtime.enter();
        account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
            controller::runtime::ForegroundPorts::default()
        })
    };
    let selection = match admission {
        StartupAdmission::Preview => None,
        StartupAdmission::Remembered(selection) => Some(selection),
    };
    let confirmed = match ownership
        .transfer_checked(
            runtime,
            commands.clone(),
            dispatch.clone(),
            epoch,
            selection,
        )
        .await
    {
        Ok(Handoff::Adopted(activation)) => Some(activation),
        Ok(Handoff::Vacant) => None,
        Ok(outcome @ (Handoff::Legacy | Handoff::RetryCatalog)) => {
            let mut current = state.lock().unwrap();
            current.switching_account = false;
            ui.set_busy(current.view.busy);
            return matches!(outcome, Handoff::RetryCatalog);
        }
        _ => {
            ui.set_error_text(
                "Couldn’t confirm account ownership. Quit to save your drafts.".into(),
            );
            return false;
        }
    };
    let selection_changed = confirmed.is_none();
    if wire_managed_accounts(
        ui,
        runtime,
        dispatch,
        events,
        shutdown,
        routes,
        confirmed,
        (state, ports),
        #[cfg(target_os = "macos")]
        file_drop,
    )
    .await
        && selection_changed
    {
        ui.set_error_text(
            "The saved sign-in changed. Sign in again to continue your drafts.".into(),
        );
    }
    false
}

async fn wire_managed_accounts(
    ui: &Postroom,
    runtime: &tokio::runtime::Handle,
    dispatch: account_dispatch::Handle,
    mut events: mpsc::UnboundedReceiver<account_dispatch::Event>,
    shutdown: Rc<shutdown::Shutdown>,
    routes: impl Into<WorkspaceRoutes>,
    confirmed: Option<account_runtime::Activation>,
    source: (&Ui, &controller::runtime::ForegroundPorts),
    #[cfg(target_os = "macos")] file_drop: &media::FileDrop,
) -> bool {
    let routes = routes.into();
    if let Some(alerts) = &routes.alerts {
        alerts.unbind(ui);
    }
    #[cfg(target_os = "macos")]
    file_drop.unbind();
    // Adoption publishes the actual ports. Use that visit or the current vacant
    // route when it already expired before the UI received the first frame.
    let initial = loop {
        match events.recv().await {
            Some(account_dispatch::Event::Foreground(Some(visit)))
                if confirmed.as_ref() == Some(&visit.activation)
                    && dispatch.is_foreground(&visit.activation) =>
            {
                break Some(visit);
            }
            Some(account_dispatch::Event::Foreground(None))
                if dispatch.exit_scope(None).is_some() =>
            {
                break None;
            }
            Some(_) => {}
            None => return false,
        }
    };
    retire_workspace(ui, source.0, source.1);
    let accounts = Rc::new(ManagedAccounts {
        reader_route: routes.reader,
        alerts: routes.alerts,
        recover_startup_selection: Cell::new(confirmed.is_none()),
        ..Default::default()
    });
    let initial = initial.and_then(|visit| {
        ManagedWorkspace::attach(
            ui,
            runtime,
            &dispatch,
            visit.into(),
            accounts.login.borrow().add_gate(),
            #[cfg(target_os = "macos")]
            file_drop,
        )
    });
    accounts
        .reader_route
        .bind_managed(&dispatch, initial.as_ref());
    accounts.bind_notifications(ui, &dispatch, initial.as_ref());
    if initial.is_none() {
        ui.set_busy(false);
    }
    shutdown::wire_managed_exit(
        &shutdown,
        ui,
        initial.as_ref().map(ManagedWorkspace::exit_owner),
        &dispatch,
        runtime,
    );
    accounts.refresh(
        ui,
        runtime,
        &dispatch,
        initial.as_ref().map(|active| &active.foreground),
    );
    let workspace = Rc::new(RefCell::new(initial));
    let (active, window, router) = (workspace.clone(), ui.as_weak(), dispatch.clone());
    let list = accounts.clone();
    let event_runtime = runtime.clone();
    #[cfg(target_os = "macos")]
    let event_drop = file_drop.clone();
    if slint::spawn_local(async move {
        while let Some(event) = events.recv().await {
            let Some(ui) = window.upgrade() else { break };
            apply_managed_event(
                &ui,
                &event_runtime,
                &router,
                &mut active.borrow_mut(),
                &shutdown,
                &list,
                event,
                #[cfg(target_os = "macos")]
                &event_drop,
            );
        }
        #[cfg(target_os = "macos")]
        event_drop.unbind();
        if let Some(ui) = window.upgrade() {
            if let Some(alerts) = &list.alerts {
                alerts.unbind(&ui);
            }
            list.login.borrow_mut().clear(&ui);
        }
    })
    .is_err()
    {
        if let Some(alerts) = &accounts.alerts {
            alerts.unbind(ui);
        }
        #[cfg(target_os = "macos")]
        file_drop.unbind();
        return false;
    }
    login_form::wire_managed(ui, runtime, dispatch.clone(), accounts.login.clone());
    wire_managed_add(
        ui,
        runtime,
        dispatch.clone(),
        workspace.clone(),
        accounts.clone(),
    );
    wire_managed_accounts_recheck(ui, runtime, &dispatch, &workspace, &accounts);
    wire_managed_switch(ui, dispatch, workspace, accounts);
    true
}

struct AddOpening(Option<Arc<AtomicBool>>);

impl Drop for AddOpening {
    fn drop(&mut self) {
        if let Some(gate) = &self.0 {
            gate.store(false, Ordering::Release);
        }
    }
}

#[cfg(test)]
fn run_add_ui_test(
    wait: std::time::Duration,
    test: impl std::future::Future<Output = ()> + 'static,
) {
    if !slint_event_loop_test::enter() {
        return;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    let completed = Rc::new(Cell::new(false));
    let finished = completed.clone();
    slint::spawn_local(async move {
        finished.set(tokio::time::timeout(wait, test).await.is_ok());
        slint::quit_event_loop().unwrap();
    })
    .unwrap();
    slint::run_event_loop_until_quit().unwrap();
    assert!(completed.get(), "Add account scenario did not complete");
}

#[cfg(test)]
async fn wait_for_add_form(ui: &Postroom) {
    while !ui.get_account_add_open() {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(32));
    }
}

fn workspace_ready_for_account_add(view: &Snapshot) -> bool {
    // During restore the worker publishes a signed-in placeholder without
    // a server. A confirmed workspace need not have a selected channel.
    view.signed_in && !view.busy && !view.server.is_empty()
}

fn wire_managed_add(
    ui: &Postroom,
    runtime: &tokio::runtime::Handle,
    dispatch: account_dispatch::Handle,
    workspace: Rc<RefCell<Option<ManagedWorkspace>>>,
    accounts: Rc<ManagedAccounts>,
) {
    if let Some(alerts) = &accounts.alerts {
        let workspace = Rc::downgrade(&workspace);
        let alerts = alerts.clone();
        accounts
            .login
            .borrow_mut()
            .on_add_resume(move |activation, release| {
                let state = workspace.upgrade().and_then(|workspace| {
                    let workspace = workspace.try_borrow().ok()?;
                    workspace
                        .as_ref()
                        .filter(|active| &active.foreground.activation == activation)
                        .map(|active| active.state.clone())
                });
                if let Some(state) = state {
                    alerts.resume_after(activation, || {
                        release();
                        let state = state.lock().unwrap();
                        !state.switching_account && !state.view.busy
                    });
                } else {
                    release();
                }
            });
    }
    let controls = ui.global::<Accounts>();
    controls.set_workspace_ready(workspace.borrow().as_ref().is_some_and(|active| {
        let state = active.state.lock().unwrap();
        !state.switching_account && workspace_ready_for_account_add(&state.view)
    }));
    controls.on_add_account({
        let window = ui.as_weak();
        let runtime = runtime.clone();
        let accounts = accounts.clone();
        let workspace = workspace.clone();
        let dispatch = dispatch.clone();
        move || {
            let Some(ui) = window.upgrade() else { return };
            let (offer, current) = (accounts.add_offer.borrow(), workspace.borrow());
            let (Some(offer), Some(active)) = (offer.as_ref(), current.as_ref()) else {
                return;
            };
            if !ui.global::<Accounts>().get_add_enabled()
                || !ui.get_accounts_open()
                || ui.get_account_add_open()
                || !ui.get_signed_in()
                || ui.get_checking_drafts()
                || ui.get_exit_warning_open()
                || active.foreground.activation != offer.source
                || active.foreground.remembered.as_ref() != Some(&offer.handle)
                || dispatch.exit_scope(Some(&offer.source)) != Some(offer.scope)
            {
                return;
            }
            let gate = accounts.login.borrow().add_gate();
            if gate.swap(true, Ordering::AcqRel) {
                return;
            }
            let opening = AddOpening(Some(gate));
            let epoch = {
                let mut state = active.state.lock().unwrap();
                // Edit and cancellation use the same A worker queue.
                if state.switching_account
                    || !state.view.signed_in
                    || !state.forward_pending_edits(&dispatch, &offer.source)
                {
                    return;
                }
                state.view.epoch
            };
            let navigation = active.foreground.ports.navigation.clone();
            let intent = next_navigation(&navigation);
            active.clear_visibility();
            let (reply, result) = tokio::sync::oneshot::channel();
            if !dispatch.foreground(
                &offer.source,
                Command::CancelPendingNavigation {
                    epoch,
                    intent,
                    reply,
                },
            ) {
                return;
            }

            let window = window.clone();
            let offer = offer.clone();
            let workspace = workspace.clone();
            let accounts = accounts.clone();
            let dispatch = dispatch.clone();
            let result = {
                let _entered = runtime.enter();
                tokio::time::timeout(std::time::Duration::from_secs(2), result)
            };
            let _ = slint::spawn_local(async move {
                let mut opening = opening;
                let Ok(Ok(Some(settled))) = result.await else {
                    return;
                };
                let Some(ui) = window.upgrade() else { return };
                if !ui.get_accounts_open()
                    || settled.epoch != epoch
                    || settled.intent != intent
                    || !settled.signed_in
                    || navigation.load(Ordering::Acquire) != intent
                    || dispatch.exit_scope(Some(&offer.source)) != Some(offer.scope)
                    || accounts.add_offer.borrow().as_ref() != Some(&offer)
                {
                    return;
                }
                let current = workspace.borrow();
                let Some(active) = current.as_ref().filter(|active| {
                    active.foreground.activation == offer.source
                        && active.foreground.remembered.as_ref() == Some(&offer.handle)
                }) else {
                    return;
                };
                let is_settled = || {
                    let state = active.state.lock().unwrap();
                    state.view.signed_in && state.view.epoch == epoch && state.view.intent == intent
                };
                // The normal event stream may have delivered the current frame
                // while this reply was queued on the UI thread.
                if !is_settled() {
                    active.render(&ui, &dispatch, &offer.source, Arc::new(settled));
                }
                if !is_settled()
                    || !ui.get_accounts_open()
                    || navigation.load(Ordering::Acquire) != intent
                    || dispatch.exit_scope(Some(&offer.source)) != Some(offer.scope)
                {
                    return;
                }

                let source_workspace = Rc::downgrade(&workspace);
                let router = dispatch.clone();
                let source_handle = offer.handle.clone();
                let opened = accounts.login.borrow_mut().open_add(
                    &ui,
                    &dispatch,
                    offer.source,
                    offer.handle,
                    offer.revision,
                    move |visit, freeze| {
                        if !router.is_foreground(visit) {
                            return false;
                        }
                        let Some(workspace) = source_workspace.upgrade() else {
                            return false;
                        };
                        let Ok(workspace) = workspace.try_borrow() else {
                            return false;
                        };
                        let Some(active) = workspace.as_ref().filter(|active| {
                            &active.foreground.activation == visit
                                && active.foreground.remembered.as_ref() == Some(&source_handle)
                        }) else {
                            return false;
                        };
                        let mut state = active.state.lock().unwrap();
                        if !freeze {
                            state.switching_account = false;
                            return true;
                        }
                        if state.switching_account
                            || !state.view.signed_in
                            || !state.forward_pending_edits(&router, visit)
                        {
                            return false;
                        }
                        state.switching_account = true;
                        true
                    },
                );
                if opened {
                    // ManagedForm now owns the gate through completion or cancel.
                    drop(opening.0.take());
                    if let Some(alerts) = &accounts.alerts {
                        alerts.invalidate_before_switch(&ui);
                    }
                    active.clear_visibility();
                    #[cfg(target_os = "macos")]
                    ui.invoke_cancel_file_drop();
                }
            });
        }
    });
    controls.on_cancel_add({
        let window = ui.as_weak();
        move || {
            if let Some(ui) = window.upgrade()
                && !ui.get_checking_drafts()
                && !ui.get_exit_warning_open()
            {
                accounts.login.borrow_mut().cancel_add(&ui);
            }
        }
    });
}

fn wire_managed_accounts_recheck(
    ui: &Postroom,
    runtime: &tokio::runtime::Handle,
    dispatch: &account_dispatch::Handle,
    workspace: &Rc<RefCell<Option<ManagedWorkspace>>>,
    accounts: &Rc<ManagedAccounts>,
) {
    let (window, runtime, dispatch) = (ui.as_weak(), runtime.clone(), dispatch.clone());
    let (workspace, accounts) = (workspace.clone(), accounts.clone());
    {
        let (window, runtime, dispatch) = (window.clone(), runtime.clone(), dispatch.clone());
        let (workspace, accounts) = (workspace.clone(), accounts.clone());
        ui.on_retry_login_catalog(move || {
            let Some(ui) = window.upgrade() else { return };
            if ui.get_login_catalog_retry()
                && !ui.get_signed_in()
                && !ui.get_busy()
                && !ui.get_checking_drafts()
                && !ui.get_exit_warning_open()
                && workspace.borrow().is_none()
            {
                ui.set_error_text("".into());
                accounts.refresh(&ui, &runtime, &dispatch, None);
            }
        });
    }
    ui.global::<Accounts>().on_recheck(move || {
        let Some(ui) = window.upgrade() else { return };
        if !ui.get_accounts_open()
            || ui.get_account_add_open()
            || ui.get_checking_drafts()
            || ui.get_exit_warning_open()
            || !ui.global::<Accounts>().get_recheck_available()
        {
            return;
        }
        let current = workspace.borrow();
        let Some(active) = current.as_ref() else {
            return;
        };
        if !active.state.lock().unwrap().switching_account {
            accounts.refresh(&ui, &runtime, &dispatch, Some(&active.foreground));
        }
    });
}

fn wire_managed_switch(
    ui: &Postroom,
    dispatch: account_dispatch::Handle,
    workspace: Rc<RefCell<Option<ManagedWorkspace>>>,
    accounts: Rc<ManagedAccounts>,
) {
    let window = ui.as_weak();
    accounts::wire(ui, accounts.projection.clone(), move |scope, request| {
        let Some(ui) = window.upgrade() else { return };
        if ui.get_account_add_open() || ui.get_checking_drafts() || ui.get_exit_warning_open() {
            return;
        }
        let accepted = if let Some(active) = workspace.borrow().as_ref() {
            active.switch(&ui, &dispatch, scope, request, accounts.alerts.as_deref())
        } else {
            !ui.get_signed_in()
                && request.foreground.is_none()
                && dispatch.switch_scoped(scope, request).is_some()
        };
        if accepted {
            accounts.login.borrow_mut().clear(&ui);
            ui.set_busy(true);
            accounts.set_busy(&ui);
        }
    });
}

fn next_navigation(navigation: &Navigation) -> u64 {
    navigation.fetch_add(1, Ordering::AcqRel) + 1
}

fn next_ui_navigation(window: &slint::Weak<Postroom>, navigation: &Navigation) -> u64 {
    let intent = next_navigation(navigation);
    if let Some(ui) = window.upgrade() {
        ui.invoke_cancel_thread_opener_focus();
        rich_body::reading::close(&ui);
        retained_drafts::invalidate(&ui);
        forward::close(&ui);
    }
    intent
}

fn open_action_result(
    ui: &Postroom,
    state: &Ui,
    commands: &Sender,
    navigation: &Navigation,
    id: String,
) {
    let state = state.lock().unwrap();
    if state.adding_account.load(Ordering::Acquire) {
        return;
    }
    let epoch = state.view.epoch;
    drop(state);
    let intent = next_navigation(navigation);
    rich_body::reading::close(ui);
    let sent = commands
        .send(Command::OpenOriginal(epoch, intent, id, false))
        .is_ok();
    // A return must not restore the result list over a route which could
    // still replace the conversation underneath it.
    if sent {
        suspend_search_return(ui);
    }
}

/// A second navigation can start after Back has already fetched the posts,
/// while membership checks are still in flight. Discard that read even if
/// the pending route's snapshots cannot replace the current conversation.
fn suspend_search_return(ui: &Postroom) {
    retained_drafts::invalidate(ui);
    // Notification navigation also enters here before its first snapshot.
    rich_body::reading::close(ui);
    let panel = ui.global::<PostActions>();
    // A channel file has no parked search. Closing it also retires the
    // verification whose completion would otherwise start a later route.
    if panel.get_channel_files_mode() {
        panel.invoke_close();
    }
    if panel.get_can_return_to_results() {
        if panel.get_checking_return() {
            // On a parked search Reload only invalidates the pending read.
            panel.invoke_reload();
        }
        panel.set_opening_original(true);
    }
}

fn wire_callbacks(
    ui: &Postroom,
    state: &Ui,
    commands: &Sender,
    navigation: &Navigation,
    visibility: &Visibility,
) {
    ui.on_find_post_row(find_post_row);
    let thread_close_focus = Rc::new(RefCell::new(None));
    ui.on_abandon_thread_opener_focus({
        let thread_close_focus = thread_close_focus.clone();
        move || {
            thread_close_focus.borrow_mut().take();
        }
    });
    ui.on_thread_opener_focus_owned({
        let (window, thread_close_focus) = (ui.as_weak(), thread_close_focus.clone());
        move || {
            let Some(ui) = window.upgrade() else {
                return false;
            };
            let focus = i_slint_core::window::WindowInner::from_pub(ui.window())
                .focus_item
                .borrow();
            let mut original = thread_close_focus.borrow_mut();
            // The closed thread's focus can disappear when its items unmount.
            // A different live item owns focus and retires this return.
            if !original
                .as_ref()
                .is_some_and(|item| focus.upgrade().is_none() || item == &*focus)
            {
                original.take();
                return false;
            }
            true
        }
    });
    ui.on_thread_opener_focus_current({
        let (state, navigation) = (state.clone(), navigation.clone());
        move || {
            let state = state.lock().unwrap();
            state.view.signed_in
                && !state.switching_account
                && state.view.intent == navigation.load(Ordering::Acquire)
        }
    });
    rich_body::reading::wire(ui, state, navigation, visibility);
    forward::wire(ui, state, commands, navigation, visibility);
    ui.on_cancel_upload({
        let (state, commands, navigation) = (state.clone(), commands.clone(), navigation.clone());
        move |batch, reply| {
            let Ok(batch) = batch.as_str().parse::<u64>() else {
                return;
            };
            let state = state.lock().unwrap();
            if let Some(scope) = controller::AttachmentScope::capture(
                &state.view,
                navigation.load(Ordering::Acquire),
                reply,
            ) {
                let _ = commands.send(Command::CancelUpload(scope, batch));
            }
        }
    });
    ui.on_open_browser_sign_in({
        let weak = ui.as_weak();
        move |server| {
            let result = mm_client::Client::browser_workspace(server.as_str())
                .map_err(|error| error.to_string())
                .and_then(|url| {
                    webbrowser::open(url.as_str())
                        .map_err(|_| "Could not open your workspace in the browser.".to_owned())
                });
            if let Some(ui) = weak.upgrade() {
                ui.set_browser_sign_in_error(result.err().unwrap_or_default().into());
            }
        }
    });
    ui.on_select_team({
        let (state, commands, navigation) = (state.clone(), commands.clone(), navigation.clone());
        let window = ui.as_weak();
        move |id| {
            let state = state.lock().unwrap();
            if state.adding_account.load(Ordering::Acquire) {
                return;
            }
            let epoch = state.view.epoch;
            drop(state);
            let _ = commands.send(Command::SelectTeam(
                epoch,
                next_ui_navigation(&window, &navigation),
                id.into(),
            ));
        }
    });
    ui.on_select_room({
        let (state, commands, navigation) = (state.clone(), commands.clone(), navigation.clone());
        let window = ui.as_weak();
        move |id| {
            let state = state.lock().unwrap();
            if state.adding_account.load(Ordering::Acquire) {
                return;
            }
            let displayed = Arc::clone(&state.view);
            drop(state);
            let _ = commands.send(Command::SelectRoom(
                displayed.epoch,
                next_ui_navigation(&window, &navigation),
                displayed.selection.team.clone(),
                id.into(),
            ));
        }
    });
    ui.on_quick_switch_current({
        let (state, navigation) = (state.clone(), navigation.clone());
        move |id| {
            let state = state.lock().unwrap();
            quick_switch::is_current(&state.view, navigation.load(Ordering::Acquire), id.as_str())
        }
    });
    ui.on_set_favorite({
        let (state, commands) = (state.clone(), commands.clone());
        move |id, favorite| {
            let state = state.lock().unwrap();
            let _ = commands.send(Command::SetFavorite(
                state.view.epoch,
                state.view.selection.team.clone(),
                id.into(),
                favorite,
            ));
        }
    });
    ui.on_open_thread({
        let (state, commands, navigation) = (state.clone(), commands.clone(), navigation.clone());
        let window = ui.as_weak();
        move |id| {
            let current = state.lock().unwrap();
            if current.adding_account.load(Ordering::Acquire) {
                return;
            }
            let view = current.view.clone();
            drop(current);
            if let Some(room) = view.selection.room.clone() {
                let intent = next_ui_navigation(&window, &navigation);
                let opener = view
                    .posts
                    .iter()
                    .any(|post| post.id == id.as_str())
                    .then(|| ThreadOpener {
                        epoch: view.epoch,
                        intent,
                        team: view.selection.team.clone(),
                        room: room.clone(),
                        post: id.to_string(),
                        thread: None,
                        closing: false,
                    });
                if commands
                    .send(Command::OpenThread(view.epoch, intent, room, id.into()))
                    .is_ok()
                {
                    state.lock().unwrap().thread_opener = opener;
                }
            }
        }
    });
    ui.on_close_thread({
        let (state, commands, navigation) = (state.clone(), commands.clone(), navigation.clone());
        let window = ui.as_weak();
        move || {
            let mut current = state.lock().unwrap();
            if current.adding_account.load(Ordering::Acquire) {
                return;
            }
            let view = current.view.clone();
            let Some(root) = view.selection.root.clone() else {
                return;
            };
            let intent = navigation.load(Ordering::Acquire);
            if current
                .pending_thread_close
                .as_ref()
                .is_some_and(|close| close.matches(&view, intent))
            {
                return;
            }
            let opener = current.thread_opener.take().filter(|opener| {
                opener.epoch == view.epoch
                    && opener.intent == view.intent
                    && opener.thread == view.selection.root
                    && !opener.closing
            });
            drop(current);
            let original_focus = window.upgrade().map(|ui| {
                i_slint_core::window::WindowInner::from_pub(ui.window())
                    .focus_item
                    .borrow()
                    .clone()
            });
            let intent = next_ui_navigation(&window, &navigation);
            if commands
                .send(Command::CloseThread(view.epoch, intent, root))
                .is_ok()
            {
                let mut current = state.lock().unwrap();
                current.pending_thread_close = Some(ThreadClose {
                    epoch: view.epoch,
                    intent,
                    selection: view.selection.clone(),
                });
                current.thread_opener = opener.map(|mut opener| {
                    *thread_close_focus.borrow_mut() = original_focus;
                    opener.intent = intent;
                    opener.closing = true;
                    opener
                });
            }
        }
    });
    ui.on_change_draft({
        let (window, state, commands) = (ui.as_weak(), state.clone(), commands.clone());
        move |text, reply| {
            let Some(window) = window.upgrade() else {
                return;
            };
            if retained_drafts::editor_writing(&window, reply) {
                return;
            }
            if let Some((epoch, key, draft)) = state.lock().unwrap().edit(text.into(), reply) {
                let _ = commands.send(Command::Edit(epoch, key, draft));
            }
        }
    });
    ui.on_change_local_draft({
        let (state, commands, navigation) = (state.clone(), commands.clone(), navigation.clone());
        move |text| {
            let mut state = state.lock().unwrap();
            if state.switching_account
                || state.adding_account.load(Ordering::Acquire)
                || state.view.intent != navigation.load(Ordering::Acquire)
            {
                return;
            }
            if let Some((destination, _)) = &state.view.local_editor {
                let destination = destination.clone();
                let (epoch, key, draft) = state.record_edit(destination, text.into());
                let _ = commands.send(Command::Edit(epoch, key, draft));
            }
        }
    });
    for reply in [false, true] {
        let (window, state, commands) = (ui.as_weak(), state.clone(), commands.clone());
        let send = move |text: slint::SharedString| {
            let Some(window) = window.upgrade() else {
                return;
            };
            if retained_drafts::editor_writing(&window, reply) {
                return;
            }
            let mut state = state.lock().unwrap();
            let Some(key) = state.view.selection.destination(reply) else {
                return;
            };
            // Submit uses the latest edit revision without making an unchanged
            // editor look like a new edit during delivery recovery.
            let saved = if reply {
                &state.view.reply_draft
            } else {
                &state.view.draft
            };
            let draft = state.pending.get(&key).unwrap_or(saved);
            let mut draft = draft.clone();
            if draft.text != text.as_str() {
                state.edit += 1;
                draft = Draft {
                    text: text.into(),
                    edit: state.edit,
                };
                state.pending.insert(key.clone(), draft.clone());
            }
            let files = if reply {
                &state.view.reply_files
            } else {
                &state.view.draft_files
            };
            let file_ids = files.iter().map(|file| file.id.clone()).collect();
            let _ = commands.send(Command::Send(state.view.epoch, key, draft, file_ids));
        };
        if reply {
            ui.on_send_reply(send);
        } else {
            ui.on_send_post(send);
        }
    }
    ui.on_discard_send({
        let (state, commands) = (state.clone(), commands.clone());
        move |reply, id| {
            let state = state.lock().unwrap();
            if let Some(key) = state.view.selection.destination(reply) {
                let _ = commands.send(Command::Discard(state.view.epoch, key, id.into()));
            }
        }
    });
    ui.on_check_delivery({
        let (state, commands) = (state.clone(), commands.clone());
        move |reply, id| {
            let state = state.lock().unwrap();
            if let Some(key) = state.view.selection.destination(reply) {
                let _ = commands.send(Command::CheckDelivery(state.view.epoch, key, id.into()));
            }
        }
    });
    ui.on_load_older({
        let (state, commands) = (state.clone(), commands.clone());
        move || {
            let _ = commands.send(Command::LoadOlder(state.lock().unwrap().view.epoch));
        }
    });
    ui.on_refresh({
        let (state, commands) = (state.clone(), commands.clone());
        move || {
            let _ = commands.send(Command::Refresh(state.lock().unwrap().view.epoch));
        }
    });
    ui.on_sign_out({
        let (state, commands, visibility) = (state.clone(), commands.clone(), visibility.clone());
        let window = ui.as_weak();
        move || {
            if let Some(window) = window.upgrade() {
                window.global::<Drafts>().invoke_close();
            }
            *visibility.lock().unwrap() = None;
            #[allow(unused_mut)]
            let mut current = state.lock().unwrap();
            #[cfg(target_os = "linux")]
            current.file_dialog.invalidate();
            let _ = commands.send(Command::SignOut(current.view.epoch));
        }
    });
    ui.on_save_reading_position({
        let state = state.clone();
        move |id, offset| {
            let mut state = state.lock().unwrap();
            if state.view.signed_in && !id.is_empty() {
                state.positions.insert(id.into(), offset.max(0.0));
            }
        }
    });
    ui.on_restore_reading_position({
        let state = state.clone();
        move |id| {
            state
                .lock()
                .unwrap()
                .positions
                .get(id.as_str())
                .copied()
                .unwrap_or_default()
        }
    });
    ui.on_remember_reading_anchor({
        let state = state.clone();
        move |address, anchor| {
            state
                .lock()
                .unwrap()
                .remember_anchor(address.into(), anchor)
        }
    });
    ui.on_recall_reading_anchor({
        let state = state.clone();
        move |address| state.lock().unwrap().recall_anchor(address.as_str())
    });
}

#[cfg(not(target_os = "linux"))]
fn wire_files(
    ui: &Postroom,
    state: &Ui,
    commands: &Sender,
    visibility: &Visibility,
    navigation: &Navigation,
) {
    ui.on_attach_file({
        let (state, commands, visibility, navigation) = (
            state.clone(),
            commands.clone(),
            visibility.clone(),
            navigation.clone(),
        );
        move |reply| {
            let (epoch, scope) = {
                let state = state.lock().unwrap();
                let intent = navigation.load(Ordering::Acquire);
                let Some(scope) = controller::AttachmentScope::capture(&state.view, intent, reply)
                else {
                    return;
                };
                (state.view.epoch, scope)
            };
            *visibility.lock().unwrap() = None;
            let selected = media::pick_files();
            let state = state.lock().unwrap();
            if !scope.matches(&state.view, navigation.load(Ordering::Acquire)) {
                return;
            }
            match selected {
                Ok(Some(paths)) => {
                    let _ = commands.send(Command::PickAttachments(scope, paths.into()));
                }
                Ok(None) => {}
                Err(error) => {
                    let _ = commands.send(Command::Notice(epoch, error.to_string()));
                }
            }
        }
    });
    ui.on_remove_file({
        let (state, commands) = (state.clone(), commands.clone());
        move |id, reply| {
            let state = state.lock().unwrap();
            if let Some(key) = state.view.selection.destination(reply) {
                let _ = commands.send(Command::RemoveAttachment(state.view.epoch, key, id.into()));
            }
        }
    });
    ui.on_download_file({
        let (state, commands, visibility) = (state.clone(), commands.clone(), visibility.clone());
        move |id| {
            let (epoch, selection, name) = {
                let state = state.lock().unwrap();
                let view = &state.view;
                let visible = view
                    .posts
                    .iter()
                    .chain(view.replies.iter())
                    .chain(&view.thread_parent);
                let file = visible
                    .flat_map(|post| &post.files)
                    .find(|file| file.id == id.as_str());
                let Some(file) = file else { return };
                (view.epoch, view.selection.clone(), file.name.clone())
            };
            let Some(key) = selection.destination(false) else {
                return;
            };
            *visibility.lock().unwrap() = None;
            let selected = media::save_file(&name);
            let state = state.lock().unwrap();
            if state.view.epoch != epoch || state.view.selection != selection {
                return;
            }
            match selected {
                Ok(Some(path)) => {
                    let _ = commands.send(Command::Download(epoch, key, id.into(), path));
                }
                Ok(None) => {}
                Err(error) => {
                    let _ = commands.send(Command::Notice(epoch, error.to_string()));
                }
            }
        }
    });
}

fn wire_accounts_read_visibility(
    ui: &Postroom,
    visibility: &Visibility,
    opened: impl Fn() + 'static,
) {
    let visibility = visibility.clone();
    ui.on_accounts_opening(move || {
        // The controller can act on the previous reader sample between ticks.
        *visibility.lock().unwrap() = None;
        opened();
    });
}

#[derive(Clone, Default)]
struct ReaderRoute(Rc<RefCell<Option<ReaderTarget>>>);

struct ReaderTarget {
    state: Ui,
    visibility: Visibility,
    posting: controller::posting_access::Visibility,
    is_current: Box<dyn Fn() -> bool>,
}

impl ReaderRoute {
    fn bind(&self, target: Option<ReaderTarget>) {
        self.clear();
        *self.0.borrow_mut() = target;
    }

    fn clear(&self) {
        if let Some(target) = self.0.borrow().as_ref() {
            *target.visibility.lock().unwrap() = None;
            target.posting.clear();
        }
    }

    fn bind_managed(&self, dispatch: &account_dispatch::Handle, active: Option<&ManagedWorkspace>) {
        self.bind(active.map(|active| {
            let router = dispatch.clone();
            let activation = active.foreground.activation.clone();
            ReaderTarget::new(&active.state, &active.foreground.ports, move || {
                router.is_foreground(&activation)
            })
        }));
    }
}

impl ReaderTarget {
    fn new(
        state: &Ui,
        ports: &controller::runtime::ForegroundPorts,
        is_current: impl Fn() -> bool + 'static,
    ) -> Self {
        Self {
            state: state.clone(),
            visibility: ports.visibility.clone(),
            posting: ports.posting_visibility.clone(),
            is_current: Box::new(is_current),
        }
    }

    fn sample(&self, channel: bool, reply: bool, receipt: bool, now: Instant) {
        let mut visible = self.visibility.lock().unwrap();
        let state = self.state.lock().unwrap();
        if !(self.is_current)() || state.switching_account {
            self.posting.clear();
            *visible = None;
            return;
        }
        #[cfg(target_os = "linux")]
        if state.file_dialog.is_open() {
            self.posting.clear();
            *visible = None;
            return;
        }
        if channel || reply {
            self.posting.sample(
                controller::posting_access::Address::from_view(&state.view),
                channel,
                reply,
                now,
            );
        } else {
            self.posting.clear();
        }
        if !receipt || !state.view.signed_in || state.view.selection.room.is_none() {
            *visible = None;
            return;
        }
        let Some(latest) = state.view.posts.last().map(|post| &post.id) else {
            *visible = None;
            return;
        };
        let selection = &state.view.selection;
        match visible.as_mut() {
            Some(sample)
                if sample.matches(state.view.epoch, state.view.intent, selection, latest)
                    && sample.fresh(now) =>
            {
                sample.sampled = now;
            }
            _ => {
                *visible = Some(VisibleRoom {
                    epoch: state.view.epoch,
                    intent: state.view.intent,
                    selection: selection.clone(),
                    latest_post: latest.clone(),
                    since: now,
                    sampled: now,
                });
            }
        }
    }
}

fn wire_retained_draft_read_visibility(ui: &Postroom, route: &ReaderRoute) {
    let route = route.clone();
    ui.on_retained_draft_opening(move || route.clear());
}

fn track_visibility(
    ui: &Postroom,
    reader_route: &ReaderRoute,
    #[cfg(target_os = "macos")] file_drop: media::FileDrop,
    #[cfg(target_os = "macos")] window_state: Rc<window_state::WindowState>,
    #[cfg(target_os = "macos")] shutdown: Rc<shutdown::Shutdown>,
) -> Timer {
    wire_retained_draft_read_visibility(ui, reader_route);
    let occluded = Rc::new(Cell::new(false));
    ui.window().on_winit_window_event({
        #[cfg(target_os = "macos")]
        let window = ui.as_weak();
        let (occluded, reader_route) = (occluded.clone(), reader_route.clone());
        move |_window, event| {
            #[cfg(target_os = "macos")]
            shutdown.connect_quit_menu(&window);
            // AppKit can terminate the process without returning from ui.run().
            // winit closes native windows synchronously during termination.
            #[cfg(target_os = "macos")]
            if matches!(event, WindowEvent::Destroyed)
                && let Some(window) = window.upgrade()
            {
                file_drop.unbind();
                shutdown.finish(&window);
            }
            #[cfg(target_os = "macos")]
            window_state.observe(_window, event);
            #[cfg(target_os = "macos")]
            file_drop.event(event);
            if let WindowEvent::Occluded(covered) = event {
                occluded.set(*covered);
            }
            // Discard the sample even if focus or visibility returns before
            // the next timer tick. The next sample must start a new dwell.
            if matches!(event, WindowEvent::Focused(_) | WindowEvent::Occluded(_)) {
                reader_route.clear();
            }
            EventResult::Propagate
        }
    });
    let timer = Timer::default();
    let weak = ui.as_weak();
    let reader_route = reader_route.clone();
    timer.start(TimerMode::Repeated, Duration::from_millis(120), move || {
        let target = reader_route.0.borrow();
        let Some(target) = target.as_ref() else {
            return;
        };
        let ui = weak.upgrade().filter(|ui| {
            !occluded.get()
                && ui.window().is_visible()
                && !ui.window().is_minimized()
                && ui.window().with_winit_window(|window| window.has_focus()) == Some(true)
        });
        let (channel, reply, receipt) = ui.as_ref().map_or((false, false, false), |ui| {
            (
                ui.get_channel_posting_visible(),
                ui.get_reply_posting_visible(),
                channel_surface_visible(ui),
            )
        });
        let unobscured = (channel || reply || receipt) && native_unobscured();
        target.sample(
            channel && unobscured,
            reply && unobscured,
            receipt && unobscured,
            Instant::now(),
        );
    });
    timer
}

fn channel_surface_visible(ui: &Postroom) -> bool {
    ui.get_channel_readable()
}

#[cfg(target_os = "macos")]
fn native_unobscured() -> bool {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSWindowOcclusionState};
    let Some(main) = MainThreadMarker::new() else {
        return false;
    };
    let app = NSApplication::sharedApplication(main);
    app.isActive()
        && app.keyWindow().is_some_and(|window| {
            window.isVisible()
                && !window.isMiniaturized()
                && window.attachedSheet().is_none()
                && window
                    .occlusionState()
                    .contains(NSWindowOcclusionState::Visible)
        })
}

#[cfg(not(target_os = "macos"))]
fn native_unobscured() -> bool {
    true
}

// A delayed notification can leave navigation ahead of the controller. If
// access to the displayed room is revoked in that interval, publish only the
// still-authorized workspace shell. Do not expose any fallback room, draft or
// preview until navigation resolves. The next diff must start at this same
// empty selection, not at the hidden/revoked conversation.
fn workspace_after_revocation(
    visible: &Snapshot,
    view: &Snapshot,
    active_lost: bool,
    team_lost: bool,
) -> Snapshot {
    let mut safe = if active_lost {
        Snapshot {
            signed_in: visible.signed_in,
            epoch: visible.epoch,
            intent: visible.intent,
            account: visible.account.clone(),
            server: visible.server.clone(),
            status: view.status.clone(),
            error: "This conversation is no longer available.".into(),
            ..Default::default()
        }
    } else {
        visible.clone()
    };
    safe.membership_revision = view.membership_revision;
    safe.denied_rooms = Arc::clone(&view.denied_rooms);
    safe.post_access_online = view.post_access_online;
    safe.posting = Default::default();
    safe.channel_panel = Default::default();
    safe.draft_panel = Default::default();
    safe.teams = view.teams.clone();
    if team_lost {
        return safe;
    }
    // The incoming directory is authoritative only for its own team. A
    // different team's rooms must neither replace nor authorize visible rows.
    let allowed = (visible.selection.team == view.selection.team).then(|| {
        view.rooms
            .iter()
            .map(|room| room.id.as_str())
            .collect::<std::collections::HashSet<_>>()
    });
    let permitted = |id: &str| {
        !view.denied_rooms.contains_key(id) && allowed.as_ref().is_none_or(|ids| ids.contains(id))
    };
    if active_lost {
        safe.team = visible.team.clone();
        safe.selection.team = visible.selection.team.clone();
        safe.rooms = visible.rooms.clone();
        safe.favorites = visible.favorites.clone();
    }
    safe.rooms.retain(|room| permitted(&room.id));
    safe.favorites.retain(|id| permitted(id));
    safe
}

// Only a single, attributable membership loss can preserve the remaining
// file hits. A reconnect, another loss or a changed route retires the search.
fn exact_file_denial<'a>(old: &Snapshot, view: &'a Snapshot) -> Option<&'a str> {
    if view.epoch != old.epoch
        || !view.signed_in
        || !old.signed_in
        || !old.post_access_online
        || !view.post_access_online
        || view.selection.team != old.selection.team
        || view.intent != old.intent
        || view.post_revision != old.post_revision
        || view.membership_revision != old.membership_revision.wrapping_add(1)
    {
        return None;
    }
    let mut added = view
        .denied_rooms
        .iter()
        .filter(|(id, _)| !old.denied_rooms.contains_key(*id));
    let (room, team) = added.next()?;
    if added.next().is_some() || team != &view.selection.team {
        return None;
    }
    let kept: std::collections::HashSet<_> = view.rooms.iter().map(|row| &row.id).collect();
    old.rooms
        .iter()
        .all(|row| row.id == *room || kept.contains(&row.id))
        .then_some(room.as_str())
}

fn render(
    ui: &Postroom,
    state: &Ui,
    navigation: &Navigation,
    visibility: &Visibility,
    view: Arc<Snapshot>,
) {
    let mut current = state.lock().unwrap();
    let new_epoch = current.view.epoch != view.epoch;
    if view.epoch < current.view.epoch
        || (!new_epoch && view.membership_revision < current.view.membership_revision)
    {
        return;
    }
    let displayed = &current.view;
    let same_team = displayed.selection.team == view.selection.team;
    let team_removed = !new_epoch
        && !same_team
        && !displayed.selection.team.is_empty()
        && displayed
            .teams
            .iter()
            .any(|(id, _)| id == &displayed.selection.team)
        && !view
            .teams
            .iter()
            .any(|(id, _)| id == &displayed.selection.team);
    let membership_changed =
        team_removed || (!new_epoch && displayed.membership_revision != view.membership_revision);
    let editing_room_removed = team_removed
        || (!new_epoch
            && displayed.selection.room.as_ref().is_some_and(|selected| {
                view.denied_rooms.contains_key(selected)
                    || (same_team
                        && displayed.rooms.iter().any(|room| &room.id == selected)
                        && !view.rooms.iter().any(|room| &room.id == selected))
            }));
    let intent = navigation.load(Ordering::Acquire);
    let pending_navigation = !new_epoch && view.intent != intent;
    let view = if pending_navigation && view.local_editor.is_some() {
        Arc::new(Snapshot {
            local_editor: None,
            ..(*view).clone()
        })
    } else {
        view
    };
    let close_reader = rich_body::reading::should_close(ui, displayed, &view, intent);
    let redact = pending_navigation
        && membership_changed
        && (editing_room_removed
            // Channel details are bound to the last confirmed membership,
            // even while a new route is loading and the room still exists.
            || displayed.channel_panel.page == controller::channel_directory::Page::Info
            || (same_team
                && room_membership::has_removed_room(&displayed.rooms, &view.rooms, |room| {
                    &room.id
                }))
            || (!view.denied_rooms.is_empty()
                && displayed
                    .rooms
                    .iter()
                    .any(|room| view.denied_rooms.contains_key(&room.id))));
    if pending_navigation && !redact && !view.workspace_withheld {
        drop(current);
        forward::retire_pending(ui, state, &view, intent);
        suspend_search_return(ui);
        sidebar_categories::close(ui);
        let preview = ui.global::<MediaPreview>();
        if !preview.get_file().is_empty() {
            preview.invoke_close(false);
        }
        // A newer navigation does not supersede an access revocation.
        if membership_changed || editing_room_removed {
            #[cfg(target_os = "macos")]
            ui.invoke_cancel_file_drop();
            composer::invalidate_access(ui);
            ui.invoke_close_quick_switch();
            drafts_panel::invalidate_access(ui);
            // Do not refresh against a route that has already been superseded.
            // Retire the visible list and its queued page before returning.
            ADDONS.with(|addons| {
                if let Some(addons) = addons.borrow().as_ref() {
                    addons.threads.retire_list();
                }
            });
            ui.global::<PostActions>().invoke_membership_changed(
                editing_room_removed,
                view.post_access_online,
                "".into(),
            );
        }
        return;
    }
    let view = if redact && !view.workspace_withheld {
        Arc::new(workspace_after_revocation(
            &current.view,
            &view,
            editing_room_removed,
            team_removed,
        ))
    } else {
        view
    };
    if !current.draft_display.render(&view, &current.pending) {
        drop(current);
        retained_drafts::invalidate(ui);
        return;
    }
    if new_epoch {
        current.pending.clear();
        current.forwarded_edits.clear();
        current.positions.clear();
        current.anchors.clear();
        current.navigation_history = navigation_history::History::default();
    }
    let history_restore = current.observe_history(
        &view,
        ui.window()
            .size()
            .to_logical(ui.window().scale_factor())
            .width,
        !pending_navigation,
    );
    current.edit = current.edit.max(view.draft.edit).max(view.reply_draft.edit);
    let local_text = view.local_editor.as_ref().map(|(key, shown)| {
        current.edit = current.edit.max(shown.edit);
        if let Some(pending) = current
            .pending
            .get(key)
            .filter(|pending| pending.edit > shown.edit)
        {
            pending.text.clone()
        } else {
            current.pending.remove(key);
            current.forwarded_edits.remove(key);
            shown.text.clone()
        }
    });
    current
        .pending_thread_close
        .take_if(|close| !close.matches(&view, intent));
    if current
        .thread_opener
        .as_ref()
        .is_some_and(|opener| opener.closing)
        && !ui.invoke_thread_opener_focus_owned()
    {
        current.thread_opener = None;
    }
    let focus_thread_opener = ThreadOpener::observe(&mut current.thread_opener, &view, intent);
    let compose = current.draft_text(&view, false);
    let reply = current.draft_text(&view, true);
    let old = std::mem::replace(&mut current.view, Arc::clone(&view));
    drop(current);
    if new_epoch || !view.signed_in || old.intent != view.intent || old.selection != view.selection
    {
        ui.invoke_cancel_thread_opener_focus();
    }
    let focus_forward_editor = forward::take_prepared(ui, state, &view, intent);
    if new_epoch {
        ui.global::<NavigationHistory>()
            .set_restore(HistoryRestore::default());
    } else if old.intent != view.intent || old.selection != view.selection {
        navigation_history::clear_focus_request(ui);
    }
    if close_reader {
        rich_body::reading::close(ui);
    }
    // A redacted snapshot can reach here while the jump is still in
    // flight. A fast jump might instead finish before any interim snapshot.
    if pending_navigation || old.intent != view.intent {
        suspend_search_return(ui);
    }
    if !pending_navigation {
        ui.global::<PostActions>().set_opening_original(false);
    }
    let room_removed =
        !new_epoch && room_membership::has_removed_room(&old.rooms, &view.rooms, |room| &room.id);
    #[cfg(target_os = "macos")]
    if new_epoch
        || membership_changed
        || room_removed
        || !view.signed_in
        || (old.post_access_online && !view.post_access_online)
        || old.selection != view.selection
        || old.intent != view.intent
    {
        ui.invoke_cancel_file_drop();
    }
    if redact {
        drafts_panel::invalidate_access(ui);
        ADDONS.with(|addons| {
            if let Some(addons) = addons.borrow().as_ref() {
                addons.threads.retire_list();
            }
        });
    }
    drafts_panel::render(ui, &view.draft_panel, &old.draft_panel);
    retained_drafts::render(ui, &view, intent);
    if new_epoch
        || membership_changed
        || room_removed
        || !view.signed_in
        || old.selection.team != view.selection.team
    {
        if view.signed_in || old.signed_in {
            composer::invalidate_access(ui);
        }
        ui.invoke_close_quick_switch();
    }
    if membership_changed || room_removed {
        let exact = if !pending_navigation && ui.global::<PostActions>().get_file_mode() {
            exact_file_denial(&old, &view)
        } else {
            None
        };
        ui.global::<PostActions>().invoke_membership_changed(
            editing_room_removed,
            view.post_access_online,
            exact.unwrap_or_default().into(),
        );
    }
    let preview = ui.global::<MediaPreview>();
    if !preview.get_file().is_empty() {
        if new_epoch
            || !view.signed_in
            || membership_changed
            || room_removed
            || (!preview.get_post().is_empty()
                && old.visible_post_revision != view.visible_post_revision)
            || old.selection != view.selection
            || old.intent != view.intent
        {
            preview.invoke_close(false);
        } else {
            media::sync_preview(ui, &view);
        }
    }
    if new_epoch || old.selection != view.selection || old.intent != view.intent {
        *visibility.lock().unwrap() = None;
    }
    if new_epoch {
        ui.set_unread_only(false);
        ui.set_mentions_only(false);
        ui.set_activity_only(false);
        ui.set_activity_rooms(ModelRc::default());
        ui.set_room_query("".into());
        ADDONS.with(|addons| {
            if let Some(addons) = addons.borrow().as_ref() {
                addons.actions.reset();
                addons.threads.reset();
                addons.reactions.reset();
            }
        });
    }

    if new_epoch || old.signed_in != view.signed_in {
        ui.global::<Availability>().invoke_close();
    }
    let composer = ui.global::<ComposerTools>();
    if new_epoch
        || old.signed_in != view.signed_in
        || (view.signed_in && !composer.get_return_mode_ready())
    {
        composer.invoke_return_session_changed();
    }
    ui.set_signed_in(view.signed_in);
    if let Some(text) = &local_text {
        if ui.get_local_draft().as_str() != text.as_str() {
            ui.set_local_draft(text.as_str().into());
        }
    } else {
        ui.set_local_draft("".into());
    }
    ui.set_local_reply(
        view.local_editor
            .as_ref()
            .is_some_and(|(key, _)| key.root.is_some()),
    );
    ui.set_local_editor(local_text.is_some());
    ui.set_workspace_withheld(view.workspace_withheld);
    ui.set_reader_access(view.post_access_online);
    channel_directory::render(ui, &view, &old);
    sidebar_categories::render(ui, &view, &old, pending_navigation);
    let switching_account = state.lock().unwrap().switching_account;
    ui.set_busy(view.busy || switching_account);
    ui.global::<Accounts>()
        .set_workspace_ready(!switching_account && workspace_ready_for_account_add(&view));
    ui.set_history_visible(view.history_visible);
    ui.set_history_loading(view.history_loading);
    ui.set_history_can_load(view.history_can_load);
    ui.set_history_label(view.history_label.as_str().into());
    ui.set_mfa_required(view.mfa_required);
    ui.set_account_label(view.account.as_str().into());
    if !view.server.is_empty() && view.server != old.server {
        ui.set_server_address(view.server.as_str().into());
    }
    ui.set_team_label(view.team.as_str().into());
    ui.set_channel_name(view.channel.as_str().into());
    ui.set_status_text(view.status.as_str().into());
    ui.set_error_text(view.error.as_str().into());
    posting_access::render(ui, &view, &old);
    ui.set_selected_team(view.selection.team.as_str().into());
    ui.set_selected_room(view.selection.room.as_deref().unwrap_or_default().into());
    ui.set_can_favorite(view.can_favorite);
    ui.set_selected_favorite(view.selected_favorite);
    ui.set_favorite_pending(view.favorite_pending);
    ui.set_thread_root(view.selection.root.as_deref().unwrap_or_default().into());
    if ui.get_draft().as_str() != compose {
        ui.set_draft(compose.into());
    }
    if ui.get_reply_draft().as_str() != reply {
        ui.set_reply_draft(reply.into());
    }
    if view.draft_files != old.draft_files {
        ui.set_draft_files(media::rows(&view.draft_files));
    }
    if view.reply_files != old.reply_files {
        ui.set_reply_files(media::rows(&view.reply_files));
    }
    ui.set_draft_uploading(view.draft_uploading);
    ui.set_reply_uploading(view.reply_uploading);
    let upload = |status: &Option<controller::UploadStatus>| {
        status
            .as_ref()
            .map(|status| UploadProgress {
                batch: status.batch.to_string().into(),
                filename: status.name.as_str().into(),
                position: status.position as i32,
                total: status.total as i32,
            })
            .unwrap_or_default()
    };
    if view.draft_upload != old.draft_upload {
        ui.set_draft_upload(upload(&view.draft_upload));
    }
    if view.reply_upload != old.reply_upload {
        ui.set_reply_upload(upload(&view.reply_upload));
    }
    if view.cancelled_upload != old.cancelled_upload {
        ui.set_cancelled_upload(
            view.cancelled_upload
                .map(|batch| batch.to_string().into())
                .unwrap_or_default(),
        );
    }
    ui.set_channel_delivery(view.channel_delivery.clone());
    ui.set_thread_delivery(view.thread_delivery.clone());
    if view.thread_parent != old.thread_parent {
        ui.set_thread_parent(
            view.thread_parent
                .as_ref()
                .map(post_row)
                .unwrap_or_default(),
        );
    }
    retained_drafts::update_restore_editor(ui, state, intent);
    update_rows(ui.get_teams(), &old.teams, &view.teams, |team| TeamRow {
        id: team.0.as_str().into(),
        name: team.1.as_str().into(),
    });
    update_sidebar_rooms(ui, &old, &view);
    update_posts(
        ui.get_posts(),
        &old.posts,
        &view.posts,
        new_epoch || view.selection.room != old.selection.room,
    );
    update_posts(
        ui.get_replies(),
        &old.replies,
        &view.replies,
        new_epoch
            || view.selection.room != old.selection.room
            || view.selection.root != old.selection.root,
    );
    forward::render(ui, state, &old, &view, intent);
    if focus_forward_editor {
        ui.invoke_focus_forward_editor();
    }
    // Live revocation can arrive before the directory reflects the removal.
    if membership_changed
        || (!new_epoch
            && !old
                .rooms
                .iter()
                .map(|r| &r.id)
                .eq(view.rooms.iter().map(|r| &r.id)))
    {
        ADDONS.with(|addons| {
            if let Some(addons) = addons.borrow().as_ref() {
                addons.threads.invalidate_membership();
            }
        });
    }
    if !new_epoch && !membership_changed && !room_removed && old.post_revision != view.post_revision
    {
        ADDONS.with(|addons| {
            if let Some(addons) = addons.borrow().as_ref() {
                addons.actions.invalidate_live();
            }
        });
    }
    if !new_epoch && old.thread_revision != view.thread_revision {
        ADDONS.with(|addons| {
            if let Some(addons) = addons.borrow().as_ref() {
                addons.threads.invalidate_live();
            }
        });
    }
    if view.posts != old.posts
        || view.replies != old.replies
        || view.thread_parent != old.thread_parent
        || new_epoch
    {
        let reactions = view
            .posts
            .iter()
            .chain(&view.replies)
            .chain(&view.thread_parent)
            .map(|post| (post.id.clone(), post.reactions.clone()));
        ADDONS.with(|addons| {
            if let Some(addons) = addons.borrow().as_ref() {
                addons.reactions.show_posts(reactions);
            }
        });
    }
    navigation_history::update_controls(ui, state, history_restore);
    if let Some(post) = focus_thread_opener {
        ui.invoke_focus_thread_opener(post.into());
    }
}

fn post_row(post: &PostLine) -> PostRow {
    PostRow {
        id: post.id.as_str().into(),
        author: post.author.as_str().into(),
        body: post.body.as_str().into(),
        formatted: rich_body::format(&post.body),
        files: media::rows(&post.files),
        month: post.time.month.into(),
        day: post.time.day.into(),
        time: if post.time.month == 0 {
            Default::default()
        } else {
            format!("{:02}:{:02}", post.time.hour, post.time.minute).into()
        },
        initials: post.initials.as_str().into(),
        replies: post.replies,
        mine: post.mine,
        pinned: post.pinned,
        edited: post.edited,
        system: post.system,
    }
}

fn update_rows<I: PartialEq, T: Clone + 'static>(
    model: ModelRc<T>,
    old: &[I],
    new: &[I],
    row: impl Fn(&I) -> T,
) {
    if old == new {
        return;
    }
    let Some(model) = model.as_any().downcast_ref::<VecModel<T>>() else {
        return;
    };
    for (index, (before, after)) in old.iter().zip(new).enumerate() {
        if before != after {
            model.set_row_data(index, row(after));
        }
    }
    for index in (new.len()..old.len()).rev() {
        model.remove(index);
    }
    for added in new.iter().skip(old.len()) {
        model.push(row(added));
    }
}

fn update_sidebar_rooms(ui: &Postroom, old: &Snapshot, view: &Snapshot) {
    if ui.get_activity_only()
        && (old.rooms != view.rooms
            || old.favorites != view.favorites
            || old.selection.room != view.selection.room
            || old.denied_rooms != view.denied_rooms)
    {
        update_activity_rooms(ui, view, chrono::Utc::now().timestamp_millis());
    }
    let counters = if old.favorites == view.favorites {
        sidebar_counter_change(&old.rooms, &view.rooms)
    } else {
        Err(())
    };
    if matches!(counters, Ok(None)) && old.selection.room == view.selection.room {
        return;
    }
    let rooms = ui.get_rooms();
    if let Ok(counters) = counters
        && let Some(model) = rooms.as_any().downcast_ref::<VecModel<RoomRow>>()
        && model.row_count() == view.rooms.len()
    {
        update_sidebar_selection_and_counters(
            model,
            old.selection.room.as_deref(),
            view.selection.room.as_deref(),
            counters,
        );
        return;
    }
    update_rows(rooms, &sidebar_rows(old), &sidebar_rows(view), Clone::clone);
    post_actions::refresh_result_rooms(ui);
}

fn sidebar_counter_change<'a>(
    old: &[controller::RoomLine],
    new: &'a [controller::RoomLine],
) -> Result<Option<&'a controller::RoomLine>, ()> {
    if old.len() != new.len() {
        return Err(());
    }
    let mut counters = None;
    for (before, after) in old.iter().zip(new) {
        if before == after {
            continue;
        }
        if before.id != after.id
            || before.name != after.name
            || before.detail != after.detail
            || before.direct != after.direct
        {
            return Err(());
        }
        if before.unread != after.unread || before.mentions != after.mentions {
            if counters.is_some() {
                return Err(());
            }
            counters = Some(after);
        }
    }
    // A counter change must identify one row even when the directory has
    // duplicate IDs. Let the positional projection handle ambiguous changes.
    if let Some(changed) = counters
        && new
            .iter()
            .filter(|room| room.id == changed.id)
            .nth(1)
            .is_some()
    {
        return Err(());
    }
    Ok(counters)
}

fn update_sidebar_selection_and_counters(
    model: &VecModel<RoomRow>,
    was_selected: Option<&str>,
    selected: Option<&str>,
    counters: Option<&controller::RoomLine>,
) {
    // The existing model supplies the stable Favorites order. Emit changes in
    // index order so the sidebar and Quick Switch keep their filtered delegates.
    for index in 0..model.row_count() {
        let Some(mut row) = model.row_data(index) else {
            continue;
        };
        let id = row.id.as_str();
        let is_selected = selected == Some(id);
        let changed = counters.filter(|room| room.id == id);
        if is_selected != (was_selected == Some(id)) || changed.is_some() {
            row.selected = is_selected;
            if let Some(room) = changed {
                row.unread = room.unread;
                row.mentions = room.mentions;
            }
            model.set_row_data(index, row);
            if selected == was_selected {
                // Only a single counter row can change with stable selection.
                break;
            }
        }
    }
}

fn sidebar_rows(view: &Snapshot) -> Vec<RoomRow> {
    let ranks: std::collections::HashMap<_, _> = view
        .favorites
        .iter()
        .enumerate()
        .map(|(index, id)| (id.as_str(), index))
        .collect();
    let mut rooms: Vec<_> = view.rooms.iter().collect();
    rooms.sort_by_key(|room| ranks.get(room.id.as_str()).copied().unwrap_or(usize::MAX));
    rooms
        .into_iter()
        .map(|room| sidebar_row(room, ranks.contains_key(room.id.as_str()), view))
        .collect()
}

fn sidebar_row(room: &controller::RoomLine, favorite: bool, view: &Snapshot) -> RoomRow {
    RoomRow {
        id: room.id.as_str().into(),
        name: room.name.as_str().into(),
        detail: room.detail.as_str().into(),
        unread: room.unread,
        mentions: room.mentions,
        direct: room.direct,
        favorite,
        selected: view.selection.room.as_ref() == Some(&room.id),
    }
}

fn wire_sidebar_activity(ui: &Postroom, state: &Ui) {
    let weak = ui.as_weak();
    let state = state.clone();
    ui.on_refresh_activity(move || {
        if let Some(ui) = weak.upgrade() {
            if ui.get_activity_only() {
                let view = Arc::clone(&state.lock().unwrap().view);
                update_activity_rooms(&ui, &view, chrono::Utc::now().timestamp_millis());
            } else {
                ui.set_activity_rooms(ModelRc::default());
            }
        }
    });
}

fn update_activity_rooms(ui: &Postroom, view: &Snapshot, now: i64) {
    use sidebar_filter::{ActivityRoom, activity_order};

    let favorites: std::collections::HashSet<_> =
        view.favorites.iter().map(String::as_str).collect();
    let candidates: Vec<_> = view
        .rooms
        .iter()
        .filter(|room| !view.denied_rooms.contains_key(&room.id))
        .collect();
    let ordered = activity_order(
        candidates.iter().map(|room| ActivityRoom {
            id: &room.id,
            last_post_at: room.last_post_at,
            favorite: favorites.contains(room.id.as_str()),
            selected: view.selection.room.as_ref() == Some(&room.id),
        }),
        now,
    );
    let rows: Vec<_> = ordered
        .into_iter()
        .map(|index| {
            let room = candidates[index];
            sidebar_row(room, favorites.contains(room.id.as_str()), view)
        })
        .collect();
    let model = ui.get_activity_rooms();
    if model.as_any().is::<VecModel<RoomRow>>() {
        let old: Vec<_> = model.iter().collect();
        update_rows(model, &old, &rows, Clone::clone);
    } else {
        ui.set_activity_rooms(ModelRc::new(VecModel::from(rows)));
    }
}

fn filter_rooms(
    rooms: ModelRc<RoomRow>,
    unread_only: bool,
    mentions_only: bool,
    query: slint::SharedString,
) -> ModelRc<RoomRow> {
    use sidebar_filter::RoomFilter;
    let mode = if mentions_only {
        RoomFilter::Mentions
    } else if unread_only {
        RoomFilter::Unread
    } else {
        RoomFilter::All
    };
    ModelRc::new(FilterModel::new(rooms, move |room: &RoomRow| {
        sidebar_filter::matches_room(
            &room.name,
            room.unread,
            room.mentions,
            mode,
            room.selected,
            &query,
        )
    }))
}

fn find_post_row(rows: ModelRc<PostRow>, id: slint::SharedString) -> i32 {
    rows.iter()
        .position(|row| row.id == id)
        .and_then(|index| i32::try_from(index).ok())
        .unwrap_or(-1)
}

fn update_posts(model: ModelRc<PostRow>, old: &[PostLine], new: &[PostLine], switched: bool) {
    let Some(rows) = model.as_any().downcast_ref::<VecModel<PostRow>>() else {
        return;
    };
    if switched {
        rows.set_vec(new.iter().map(post_row).collect::<Vec<_>>());
        return;
    }
    // History pages prepend without replacing the surviving native rows.
    // The ListView then resolves the remembered post ID at its new index.
    if let Some(first) = old.first()
        && let Some(prefix) = new.iter().position(|row| row.id == first.id)
        && prefix > 0
        && old.iter().zip(&new[prefix..]).all(|(a, b)| a.id == b.id)
        && new.len() >= prefix + old.len()
    {
        for (index, added) in new.iter().take(prefix).enumerate() {
            rows.insert(index, post_row(added));
        }
        for (index, (left, right)) in old.iter().zip(&new[prefix..]).enumerate() {
            if left != right {
                rows.set_row_data(index + prefix, post_row(right));
            }
        }
        for added in new.iter().skip(prefix + old.len()) {
            rows.push(post_row(added));
        }
        return;
    }
    // A rolling server page can lose its oldest row while appending a new
    // one. Keep the surviving rows and deliver individual model notifications.
    if let Some(first) = new.first()
        && let Some(start) = old.iter().position(|row| row.id == first.id)
        && start > 0
        && old[start..]
            .iter()
            .zip(new)
            .all(|(left, right)| left.id == right.id)
    {
        for _ in 0..start {
            rows.remove(0);
        }
        update_rows(model, &old[start..], new, post_row);
    } else {
        update_rows(model, old, new, post_row);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod access_loss;

    #[test]
    fn sparse_sidebar_updates_match_sorted_projection() {
        let mut old = Snapshot {
            rooms: [("a", "Alpha"), ("b", "Beta"), ("a", "Second alpha")]
                .into_iter()
                .map(|(id, name)| controller::RoomLine {
                    id: id.into(),
                    name: name.into(),
                    detail: String::new(),
                    unread: 2,
                    mentions: 1,
                    last_post_at: 0,
                    direct: false,
                })
                .collect(),
            favorites: vec!["b".into(), "a".into(), "b".into()],
            ..Snapshot::default()
        };
        old.selection.room = Some("a".into());
        for (selection, counter_change) in [("b", false), ("a", true), ("b", true)] {
            let mut view = old.clone();
            view.selection.room = Some(selection.into());
            if counter_change {
                view.rooms[1].unread = 0;
                view.rooms[1].mentions = 0;
            }
            let counters = sidebar_counter_change(&old.rooms, &view.rooms).unwrap();
            let model = VecModel::from(sidebar_rows(&old));
            update_sidebar_selection_and_counters(
                &model,
                old.selection.room.as_deref(),
                view.selection.room.as_deref(),
                counters,
            );
            assert_eq!(model.iter().collect::<Vec<_>>(), sidebar_rows(&view));
        }

        let mut view = old.clone();
        view.rooms[0].last_post_at = 100;
        view.rooms[1].last_post_at = 200;
        assert!(matches!(
            sidebar_counter_change(&old.rooms, &view.rooms),
            Ok(None)
        ));
        view.rooms[1].unread = 0;
        assert_eq!(
            sidebar_counter_change(&old.rooms, &view.rooms)
                .unwrap()
                .map(|row| row.id.as_str()),
            Some("b")
        );

        let mut view = old.clone();
        view.rooms[0].unread = 0;
        assert!(sidebar_counter_change(&old.rooms, &view.rooms).is_err());
        view = old.clone();
        view.rooms.swap(0, 2);
        assert!(sidebar_counter_change(&old.rooms, &view.rooms).is_err());
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered workspace menu controls"]
    fn workspace_menu_dispatches_before_its_buttons_are_destroyed() {
        use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
        use slint::platform::PointerEventButton;

        assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.window().set_size(slint::PhysicalSize::new(670, 640));
        ui.set_signed_in(true);
        ui.set_selected_team("team".into());
        ui.set_selected_room("channel".into());
        ui.set_account_label("Fixture".into());
        let log = Rc::new(RefCell::new(Vec::new()));
        let browser = log.clone();
        ui.on_open_web_workspace(move || browser.borrow_mut().push("browser"));
        let refresh = log.clone();
        ui.on_refresh(move || refresh.borrow_mut().push("refresh"));
        let pinned = log.clone();
        ui.global::<PostActions>()
            .on_show_pinned(move || pinned.borrow_mut().push("pinned"));
        ui.show().unwrap();
        let click = |label: &str| {
            mock_elapsed_time(Duration::from_millis(32));
            ElementHandle::find_by_accessible_label(&ui, label)
                .find(|item| item.accessible_role() == Some(AccessibleRole::Button))
                .unwrap_or_else(|| panic!("missing button {label}"))
                .mock_single_click(PointerEventButton::Left);
        };
        for action in [
            "Open Mattermost in browser",
            "Refresh conversations",
            "Pinned messages",
        ] {
            click("Workspace menu");
            click(action);
        }
        assert_eq!(log.borrow().as_slice(), ["browser", "refresh", "pinned"]);
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered workspace controls"]
    fn workspace_menu_dispatches_sign_out() {
        use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
        use slint::platform::PointerEventButton;
        use std::{cell::Cell, rc::Rc, time::Duration};

        assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
        i_slint_backend_testing::init_no_event_loop();
        for (width, height) in [(1180, 790), (640, 500)] {
            let ui = Postroom::new().unwrap();
            ui.global::<ChannelDirectory>().set_info_available(true);
            ui.window()
                .set_size(slint::PhysicalSize::new(width, height));
            ui.set_signed_in(true);
            ui.set_supports_notifications(true);
            ui.set_account_label("Fixture account".into());
            ui.set_selected_room("fixture-room".into());
            let requests = Rc::new(Cell::new(0));
            let callback = requests.clone();
            ui.on_sign_out(move || callback.set(callback.get() + 1));
            ui.show().unwrap();

            let button = |label| {
                ElementHandle::find_by_accessible_label(&ui, label)
                    .find(|item| item.accessible_role() == Some(AccessibleRole::Button))
                    .unwrap_or_else(|| panic!("Missing button {label}"))
            };
            mock_elapsed_time(Duration::from_millis(32));
            let opener = button("Workspace menu");
            let popup_top = opener.absolute_position().y + opener.size().height + 5.0;
            opener.mock_single_click(PointerEventButton::Left);
            mock_elapsed_time(Duration::from_millis(32));
            let sign_out = button("Sign out");
            // The test backend gives positions inside the popup window.
            // Count the toolbar offset and require the full bottom padding.
            let bottom = popup_top + sign_out.absolute_position().y + sign_out.size().height;
            assert!(
                bottom + 8.0 <= height as f32,
                "Sign out extends to {bottom}, window height is {height}"
            );
            sign_out.mock_single_click(PointerEventButton::Left);
            mock_elapsed_time(Duration::from_millis(32));
            assert_eq!(requests.get(), 1);
            assert_eq!(
                ElementHandle::find_by_accessible_label(&ui, "Sign out").count(),
                0
            );
        }
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for menu labels and focus"]
    fn workspace_menu_arrows_skip_hidden_and_unavailable_actions() {
        use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
        use slint::platform::{Key, PointerEventButton, WindowEvent};
        use std::time::Duration;

        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.window().set_size(slint::PhysicalSize::new(640, 500));
        ui.set_signed_in(true);
        ui.set_selected_team("team".into());
        ui.set_selected_room("room".into());
        ui.set_account_label("Fixture account".into());
        ui.set_supports_notifications(true);
        ui.global::<ChannelDirectory>().set_info_available(true);
        ui.set_draft("Unsent".into());
        ui.show().unwrap();
        ui.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        let tick = || mock_elapsed_time(Duration::from_millis(32));
        tick();
        let open = || {
            ElementHandle::find_by_accessible_label(&ui, "Workspace menu")
                .find(|item| item.accessible_role() == Some(AccessibleRole::Button))
                .unwrap()
                .mock_single_click(PointerEventButton::Left);
            tick();
        };
        let focused_item = || {
            i_slint_core::window::WindowInner::from_pub(ui.window())
                .focus_item
                .borrow()
                .upgrade()
                .expect("a visible control should hold focus")
        };
        let focus_label = || {
            focused_item()
                .accessible_string_property(
                    i_slint_core::accessibility::AccessibleStringProperty::Label,
                )
                .unwrap_or_default()
        };
        let press = |key: Key| {
            let text: slint::SharedString = key.into();
            ui.window()
                .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            tick();
            ui.window()
                .dispatch_event(WindowEvent::KeyReleased { text });
            tick();
        };
        // Accessibility activation does not require a preceding mouse press.
        ElementHandle::find_by_accessible_label(&ui, "Message")
            .find(|element| element.accessible_role() == Some(AccessibleRole::TextInput))
            .unwrap()
            .mock_single_click(PointerEventButton::Left);
        tick();
        assert_eq!(focus_label(), "Message");
        ElementHandle::find_by_accessible_label(&ui, "Workspace menu")
            .find(|element| element.accessible_role() == Some(AccessibleRole::Button))
            .unwrap()
            .invoke_accessible_default_action();
        tick();
        assert_eq!(focus_label(), "Drafts");
        press(Key::Escape);
        assert_eq!(focus_label(), "Workspace menu");
        open();
        assert_eq!(focus_label(), "Drafts");
        for label in [
            "Members",
            "Channel info",
            "Switch conversation",
            "Open Mattermost in browser",
            "Channel categories",
            "Pinned messages",
            "Refresh conversations",
            "Notifications…",
            "Appearance…",
            "Accounts…",
            "Sign out",
            "Change availability for Fixture account",
            "Drafts",
        ] {
            press(Key::DownArrow);
            assert_eq!(focus_label(), label);
        }
        press(Key::UpArrow);
        assert_eq!(focus_label(), "Change availability for Fixture account");
        press(Key::UpArrow);
        assert_eq!(focus_label(), "Sign out");
        press(Key::UpArrow);
        assert_eq!(focus_label(), "Accounts…");
        press(Key::UpArrow);
        assert_eq!(focus_label(), "Appearance…");
        press(Key::DownArrow);
        assert_eq!(focus_label(), "Accounts…");
        press(Key::Return);
        assert!(ui.get_accounts_open());
        assert_eq!(focus_label(), "Close accounts");
        press(Key::Escape);
        assert!(!ui.get_accounts_open());
        assert_eq!(focus_label(), "Workspace menu");
        ui.set_supports_notifications(false);
        ui.global::<ChannelDirectory>().set_info_available(false);
        ui.set_selected_room("".into());
        ui.set_busy(true);
        tick();
        open();
        assert_eq!(focus_label(), "Drafts");
        press(Key::DownArrow);
        assert_eq!(focus_label(), "Open Mattermost in browser");
        press(Key::DownArrow);
        assert_eq!(focus_label(), "Appearance…");
        press(Key::DownArrow);
        assert_eq!(focus_label(), "Change availability for Fixture account");
        press(Key::UpArrow);
        assert_eq!(focus_label(), "Appearance…");
        press(Key::UpArrow);
        assert_eq!(focus_label(), "Open Mattermost in browser");
        press(Key::Escape);
        assert_eq!(focus_label(), "Workspace menu");
        assert_eq!(ui.get_draft(), "Unsent");
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for the timestamp of a visible message"]
    fn changing_language_relabels_visible_post_time_without_replacing_the_row() {
        use i_slint_backend_testing::{ElementHandle, mock_elapsed_time};
        use std::time::Duration;
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        let mut line = post("local-time");
        line.time = controller::PostTime {
            month: 12,
            day: 5,
            hour: 9,
            minute: 4,
        };
        line.body = "Body".into();
        line.author = "Fixture".into();
        let row = post_row(&line);
        ui.window().set_size(slint::PhysicalSize::new(1180, 790));
        ui.set_signed_in(true);
        ui.set_selected_room("fixture".into());
        ui.set_posts(ModelRc::new(VecModel::from(vec![row])));
        ui.show().unwrap();
        let label = |language, expected| {
            slint::select_bundled_translation(language).unwrap();
            mock_elapsed_time(Duration::from_millis(100));
            assert!(
                ElementHandle::find_by_accessible_label(&ui, expected)
                    .next()
                    .is_some(),
                "missing {expected}"
            );
        };
        label("en", "Fixture Dec 5, 09:04");
        label("ru", "Fixture 5 дек., 09:04");
        label("en", "Fixture Dec 5, 09:04");
    }

    #[test]
    fn reader_route_samples_only_the_current_workspace_ports() {
        let state = |epoch| {
            Arc::new(Mutex::new(UiState {
                view: Arc::new(Snapshot {
                    signed_in: true,
                    epoch,
                    selection: workspace::Selection {
                        team: "team".into(),
                        room: Some("room".into()),
                        ..Default::default()
                    },
                    posts: vec![post("tail")],
                    ..Default::default()
                }),
                ..Default::default()
            }))
        };
        let a = controller::runtime::ForegroundPorts::default();
        let b = controller::runtime::ForegroundPorts::default();
        let current = Rc::new(Cell::new(true));
        let route = ReaderRoute::default();
        let a_current = current.clone();
        route.bind(Some(ReaderTarget::new(&state(1), &a, move || {
            a_current.get()
        })));
        let now = Instant::now();
        let sample = |time| {
            route
                .0
                .borrow()
                .as_ref()
                .unwrap()
                .sample(false, false, true, time);
        };
        sample(now);
        assert_eq!(a.visibility.lock().unwrap().as_ref().unwrap().epoch, 1);
        assert!(b.visibility.lock().unwrap().is_none());

        // The dispatcher may invalidate A before its foreground event reaches Slint.
        current.set(false);
        sample(now);
        assert!(a.visibility.lock().unwrap().is_none());

        route.bind(Some(ReaderTarget::new(&state(2), &b, || true)));
        let switched = now + Duration::from_secs(1);
        sample(switched);
        let b_sample = b.visibility.lock().unwrap().take().unwrap();
        assert_eq!(b_sample.epoch, 2);
        assert_eq!(b_sample.since, switched);
        *b.visibility.lock().unwrap() = Some(b_sample);

        route.bind(None);
        assert!(b.visibility.lock().unwrap().is_none());
        assert!(a.visibility.lock().unwrap().is_none());
    }

    fn startup_handoff_test_state() -> Ui {
        Arc::new(Mutex::new(UiState {
            view: Arc::new(Snapshot {
                epoch: 1,
                signed_in: true,
                resumed_remembered: Some(
                    serde_json::from_value(serde_json::json!({
                        "account": "01".repeat(32),
                        "generation": "02".repeat(32),
                    }))
                    .unwrap(),
                ),
                server: "http://127.0.0.1:8123/".into(),
                ..Default::default()
            }),
            ..Default::default()
        }))
    }

    #[tokio::test]
    async fn startup_handoff_waits_for_accounts_to_close_and_rechecks_the_same_session() {
        use i_slint_backend_testing::{init_no_event_loop, mock_elapsed_time};
        use std::{future::poll_fn, task::Poll};

        init_no_event_loop();
        for replace_session in [false, true] {
            let ui = Postroom::new().unwrap();
            ui.show().unwrap();
            ui.set_signed_in(true);
            // Finish the sign-in UI transition before Accounts opens during
            // the catalog read. Its change handler closes an open Accounts popup.
            mock_elapsed_time(Duration::ZERO);
            let state = startup_handoff_test_state();
            let changes = watch_startup_handoff_ui(&ui, &Visibility::default());
            let window = ui.as_weak();
            let checks = Cell::new(0);
            let (catalog_ui, catalog_checks) = (&ui, &checks);
            let wait =
                wait_for_startup_handoff(&window, &state, 1, false, changes, move |_| async move {
                    catalog_checks.set(catalog_checks.get() + 1);
                    if catalog_checks.get() == 1 {
                        // Simulate Accounts opening while the first catalog read is outstanding.
                        catalog_ui.invoke_open_accounts();
                    }
                    Ok(Some(()))
                });
            tokio::pin!(wait);
            poll_fn(|cx| {
                assert!(wait.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            assert!(ui.get_accounts_open());
            assert_eq!(checks.get(), 1);
            mock_elapsed_time(Duration::from_millis(32));
            assert!(ui.get_accounts_open());
            poll_fn(|cx| {
                assert!(wait.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            assert_eq!(checks.get(), 1);

            if replace_session {
                let mut state = state.lock().unwrap();
                Arc::make_mut(&mut state.view).epoch = 2;
            }
            ui.invoke_close_accounts();
            mock_elapsed_time(Duration::from_millis(32));
            let ready = tokio::time::timeout(Duration::from_secs(2), &mut wait)
                .await
                .expect("closing Accounts must wake the startup handoff");
            assert_eq!(ready.is_some(), !replace_session);
            assert_eq!(checks.get(), if replace_session { 1 } else { 2 });
            ui.hide().unwrap();
        }
    }

    #[tokio::test]
    async fn startup_handoff_retries_catalog_read_after_accounts_reopens() {
        check_startup_catalog_retry(false).await;
    }

    #[tokio::test]
    async fn startup_handoff_drops_catalog_retry_after_account_change() {
        check_startup_catalog_retry(true).await;
    }

    async fn check_startup_catalog_retry(replace_account: bool) {
        use i_slint_backend_testing::{init_no_event_loop, mock_elapsed_time};
        use std::{future::poll_fn, task::Poll};

        init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.show().unwrap();
        ui.set_signed_in(true);
        let state = startup_handoff_test_state();
        let changes = watch_startup_handoff_ui(&ui, &Visibility::default());
        let window = ui.as_weak();
        let checks = Cell::new(0);
        let wait = wait_for_startup_handoff(&window, &state, 1, false, changes, |_| async {
            checks.set(checks.get() + 1);
            if checks.get() == 1 {
                Err(())
            } else {
                Ok(Some(()))
            }
        });
        tokio::pin!(wait);
        let pending = |poll: Poll<Option<(Postroom, ())>>| {
            assert!(poll.is_pending());
            Poll::Ready(())
        };
        poll_fn(|cx| pending(wait.as_mut().poll(cx))).await;
        assert_eq!(checks.get(), 1);
        // Recovering the catalog alone must not trigger a retry.
        mock_elapsed_time(Duration::from_secs(1));
        poll_fn(|cx| pending(wait.as_mut().poll(cx))).await;
        assert_eq!(checks.get(), 1);

        ui.invoke_open_accounts();
        assert!(ui.get_accounts_open());
        mock_elapsed_time(Duration::from_millis(32));
        poll_fn(|cx| pending(wait.as_mut().poll(cx))).await;
        assert_eq!(checks.get(), 1);

        if replace_account {
            let mut state = state.lock().unwrap();
            let view = Arc::make_mut(&mut state.view);
            view.epoch = 2;
            view.server = "http://127.0.0.1:8124/".into();
            view.resumed_remembered = Some(
                serde_json::from_value(serde_json::json!({
                    "account": "03".repeat(32),
                    "generation": "04".repeat(32),
                }))
                .unwrap(),
            );
        }
        ui.invoke_close_accounts();
        mock_elapsed_time(Duration::from_millis(32));
        let admitted = tokio::time::timeout(Duration::from_secs(2), &mut wait)
            .await
            .expect("closing Accounts must resolve the retry");
        assert_eq!(admitted.is_some(), !replace_account);
        assert_eq!(checks.get(), if replace_account { 1 } else { 2 });
        ui.hide().unwrap();
    }

    fn post(id: &str) -> PostLine {
        PostLine {
            id: id.into(),
            author: String::new(),
            body: String::new(),
            time: Default::default(),
            initials: String::new(),
            replies: 0,
            mine: false,
            pinned: false,
            edited: false,
            system: false,
            files: vec![],
            reactions: vec![],
        }
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered timeline controls"]
    fn rolling_live_page_follows_latest_after_switch_and_preserves_reading_position() {
        use i_slint_backend_testing::{ElementHandle, init_no_event_loop, mock_elapsed_time};
        use slint::{LogicalPosition, platform::WindowEvent};
        use std::time::Duration;

        assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
        init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.set_posts(ModelRc::new(VecModel::<PostRow>::default()));
        ui.on_find_post_row(find_post_row);
        let state = Ui::default();
        let navigation = Navigation::default();
        let visibility = Visibility::default();
        let view = state.clone();
        ui.on_save_reading_position(move |room, offset| {
            view.lock().unwrap().positions.insert(room.into(), offset);
        });
        let view = state.clone();
        ui.on_restore_reading_position(move |room| {
            view.lock()
                .unwrap()
                .positions
                .get(room.as_str())
                .copied()
                .unwrap_or_default()
        });
        let view = state.clone();
        ui.on_remember_reading_anchor(move |room, anchor| {
            view.lock().unwrap().remember_anchor(room.into(), anchor);
        });
        let view = state.clone();
        ui.on_recall_reading_anchor(move |room| view.lock().unwrap().recall_anchor(room.as_str()));
        ui.window().set_size(slint::PhysicalSize::new(1180, 790));
        ui.show().unwrap();

        let rendered = |id: &str| {
            ElementHandle::find_by_accessible_label(&ui, id)
                .next()
                .is_some()
        };
        let page = |room: &str, start: usize| {
            (start..start + 60)
                .map(|index| {
                    let label = format!("{room} message {index}");
                    let mut row = post(&label);
                    row.author = "Fixture".into();
                    row.body = label;
                    row
                })
                .collect()
        };
        let show = |room: &str, start: usize, intent| {
            let mut snap = Snapshot {
                epoch: 1,
                intent,
                signed_in: true,
                history_visible: true,
                history_label: "Load older posts".into(),
                history_can_load: true,
                error: "Signed in for this session. The sign-in could not be saved.".into(),
                channel: room.into(),
                posts: page(room, start),
                ..Snapshot::default()
            };
            snap.selection.room(Some(room.into()));
            navigation.store(intent, std::sync::atomic::Ordering::Release);
            render(&ui, &state, &navigation, &visibility, snap.into());
            for _ in 0..12 {
                mock_elapsed_time(Duration::from_millis(35));
                let _ = ui.get_channel_reading_offset();
            }
        };

        show("A", 0, 1);
        show("B", 0, 2);
        assert!(ui.get_channel_readable());
        assert!(rendered("B message 59"));
        show("B", 1, 2);
        assert_eq!(ui.get_posts().row_data(59).unwrap().id, "B message 60");
        assert!(
            ui.get_channel_readable(),
            "a live rolling page must stay at the bottom"
        );
        assert!(
            rendered("B message 60"),
            "the new tail must be mounted without leaving B"
        );
        assert!(!rendered("A message 59"));

        ui.window().dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(850., 570.),
            delta_x: 0.,
            delta_y: 1200.,
        });
        for _ in 0..12 {
            mock_elapsed_time(Duration::from_millis(35));
            let _ = ui.get_channel_reading_offset();
        }
        let anchor = state.lock().unwrap().recall_anchor("B");
        assert!(
            !anchor.post_id.is_empty(),
            "the scroll must store an older post anchor"
        );
        assert!(rendered(anchor.post_id.as_str()));
        show("B", 2, 2);
        assert!(!ui.get_channel_readable());
        assert!(!rendered("B message 61"));
        assert!(
            rendered(anchor.post_id.as_str()),
            "the same older post stays mounted"
        );
        show("A", 0, 3);
        assert!(
            ui.get_channel_readable(),
            "B's saved reading position must not affect A"
        );
        assert!(rendered("A message 59"));
        assert!(!rendered(anchor.post_id.as_str()));
    }

    #[test]
    fn reading_anchor_follows_post_identity_after_prepend_and_isolates_thread_and_room() {
        let mut view = Snapshot {
            posts: vec![post("root")],
            replies: vec![post("reply")],
            ..Snapshot::default()
        };
        view.selection.room(Some("room".into()));
        view.selection.thread(Some("root".into()));
        let mut state = UiState {
            view: view.into(),
            ..UiState::default()
        };
        state.remember_anchor(
            "room".into(),
            ReadingAnchor {
                post_id: "root".into(),
                row: 0,
                relative_y: 12.0,
            },
        );
        state.remember_anchor(
            "thread:root".into(),
            ReadingAnchor {
                post_id: "reply".into(),
                row: 0,
                relative_y: 6.0,
            },
        );

        Arc::make_mut(&mut state.view)
            .posts
            .insert(0, post("older"));
        let root = state.recall_anchor("room");
        assert_eq!((root.row, root.relative_y), (1, 12.0));
        let reply = state.recall_anchor("thread:root");
        assert_eq!((reply.row, reply.relative_y), (0, 6.0));

        Arc::make_mut(&mut state.view)
            .posts
            .retain(|post| post.id != "root");
        assert_eq!(state.recall_anchor("room").row, -1);
        state.remember_anchor("thread:root".into(), ReadingAnchor::default());
        assert!(state.recall_anchor("thread:root").post_id.is_empty());
        assert_eq!(state.recall_anchor("room").post_id.as_str(), "root");
    }
}
