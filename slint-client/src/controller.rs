#[cfg(test)]
mod cancel_navigation_test;
pub(crate) mod channel_directory;
mod downloads;
#[cfg(test)]
#[path = "controller/downloads_test.rs"]
mod downloads_test;
mod draft_attachments;
pub(crate) mod draft_handoff;
pub(crate) mod drafts_panel;
pub(crate) mod forward;
pub(crate) mod manual_auth;
#[cfg(test)]
#[path = "controller/media_access_test.rs"]
mod media_access_test;
#[path = "navigation_history/controller.rs"]
mod navigation_history;
pub(crate) mod posting_access;
pub(crate) mod retained_drafts;
pub(crate) mod runtime;
mod session_binding;
pub(crate) mod sidebar_categories;
mod uploads;
use uploads::Uploads;
pub(crate) use uploads::{AttachmentScope, UploadStatus};

use crate::workspace::{Attempt, Destination, Draft, Selection, Workspace};
use crate::{
    DeliveryState,
    draft_io::{DraftFence, DraftWriter},
    room_membership::removed_room_ids,
};
use chrono::{DateTime, Datelike, Local, Timelike};
use draft_attachments::AttachmentCheck;
use local_state::{
    ConfirmedSend, LocalState, PendingSend, SavedSession, SessionHandle, SessionRemoval,
};
use manual_auth::{SignInAttempt, can_retry_mfa};
use session_binding::{Activation, Binding, Remember, Resume, Sessions};

#[cfg(not(test))]
type RuntimeCatalog = local_state::SessionCatalog;
#[cfg(test)]
type RuntimeCatalog = send_tests::credentials::FakeCatalog;
type RuntimeBinding = Binding<<RuntimeCatalog as session_binding::Catalog>::Temporary>;

pub(crate) fn same_startup_selection(
    expected: &local_state::SessionIndex,
    current: &local_state::SessionIndex,
) -> bool {
    expected.active == current.active
        && expected.active_revision == current.active_revision
        && expected.profiles == current.profiles
}

pub(crate) fn owner_selection_is_current(
    handle: &SessionHandle,
    startup: Option<&local_state::SessionIndex>,
) -> bool {
    open_sessions()
        .and_then(|sessions| sessions.index())
        .is_ok_and(|index| {
            index.active.as_ref() == Some(handle)
                && startup.is_none_or(|expected| same_startup_selection(expected, &index))
        })
}

fn open_sessions() -> local_state::Result<Sessions<RuntimeCatalog>> {
    #[cfg(not(test))]
    return Sessions::open();
    #[cfg(test)]
    Ok(Sessions::with_catalog(RuntimeCatalog::default()))
}

use mm_client::{
    Client, Error, FileError, FileInfo, LiveEvent, MAX_POST_FILES, OpenOriginal, Post,
    ReactionCount, Room, Team,
};
use std::{
    collections::{HashMap, HashSet},
    future::pending,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::mpsc,
    task::{AbortHandle, JoinSet},
    time::{Instant, MissedTickBehavior, interval},
};
use uuid::Uuid;

const HISTORY_PAGE: usize = 60;
const HISTORY_MAX: usize = 180;
const ONLINE_REFRESH: Duration = Duration::from_secs(30);
const OFFLINE_REFRESH: Duration = Duration::from_secs(5);
const DIRECTORY_REFRESH: Duration = Duration::from_secs(30);
const READ_DWELL: Duration = Duration::from_millis(350);
const VISIBILITY_FRESHNESS: Duration = Duration::from_millis(500);

pub(crate) type ClientSlot = Arc<Mutex<Option<(Client, u64)>>>;
pub(crate) type Navigation = Arc<AtomicU64>;
pub(crate) type Visibility = Arc<Mutex<Option<VisibleRoom>>>;

#[derive(Clone)]
pub(crate) struct VisibleRoom {
    pub epoch: u64,
    pub intent: u64,
    pub selection: Selection,
    pub latest_post: String,
    pub since: Instant,
    pub sampled: Instant,
}

impl VisibleRoom {
    pub(crate) fn matches(
        &self,
        epoch: u64,
        intent: u64,
        selection: &Selection,
        latest_post: &str,
    ) -> bool {
        self.epoch == epoch
            && self.intent == intent
            && &self.selection == selection
            && self.latest_post == latest_post
    }

    pub(crate) fn fresh(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.sampled) <= VISIBILITY_FRESHNESS
    }

    fn ready(
        &self,
        epoch: u64,
        intent: u64,
        selection: &Selection,
        latest_post: &str,
        now: Instant,
    ) -> bool {
        self.matches(epoch, intent, selection, latest_post)
            && now.saturating_duration_since(self.since) >= READ_DWELL
            && self.fresh(now)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum OwnerTransferReply {
    Accepted,
    Retained,
    CatalogUnavailable,
}

pub(crate) enum Command {
    DescribeOwner(
        u64,
        tokio::sync::oneshot::Sender<Option<runtime::OwnerRoute>>,
    ),
    TransferOwner(
        runtime::OwnerIdentity,
        Option<Arc<local_state::SessionIndex>>,
        tokio::sync::oneshot::Sender<OwnerTransferReply>,
    ),
    SidebarCategories(u64, String, sidebar_categories::Action),
    Forward(forward::Action),
    DraftPanel(u64, u64, drafts_panel::Action),
    RetainedDraft(u64, u64, retained_drafts::Action),
    Resume,
    Login {
        server: String,
        login: String,
        secret: String,
    },
    Verify(u64, String),
    CancelVerification(u64),
    SelectTeam(u64, u64, String),
    SelectRoom(u64, u64, String, String),
    OpenThread(u64, u64, String, String),
    CloseThread(u64, u64, String),
    OpenOriginal(u64, u64, String, bool),
    OpenFollowedThread {
        epoch: u64,
        intent: u64,
        source: Selection,
        root: String,
    },
    CancelPendingNavigation {
        epoch: u64,
        intent: u64,
        reply: tokio::sync::oneshot::Sender<Option<Snapshot>>,
    },
    VisitHistory(u64, u64, crate::navigation_history::Address, Option<String>),
    MarkUnread(u64, String, String),
    SetFavorite(u64, String, String, bool),
    Channel(u64, u64, channel_directory::Action),
    PostChanged(u64, crate::post_actions::ConfirmedChange),
    ReactionEmojiUsed(u64, String, &'static str),
    PickAttachments(AttachmentScope, crate::media::AttachmentSelection),
    MissingMembership {
        epoch: u64,
        team: Option<String>,
        room: String,
    },
    CancelUpload(AttachmentScope, u64),
    RemoveAttachment(u64, Destination, String),
    Download(u64, Destination, String, PathBuf),
    Discard(u64, Destination, String),
    CheckDelivery(u64, Destination, String),
    Notice(u64, String),
    Edit(u64, Destination, Draft),
    Send(u64, Destination, Draft, Vec<String>),
    Refresh(u64),
    RefreshPosting(posting_access::Address),
    LoadOlder(u64),
    SignOut(u64),
    CheckDrafts(tokio::sync::oneshot::Sender<bool>),
    Shutdown(crate::draft_io::ExitMode),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RoomLine {
    pub id: String,
    pub name: String,
    pub detail: String,
    pub unread: i32,
    pub mentions: i32,
    pub last_post_at: i64,
    pub direct: bool,
}

// Snapshots are compared on every edit. Keep local clock components small
// and let the visible Slint row format them only when it changes.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct PostTime {
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
}

fn post_time(created_at: i64) -> PostTime {
    let Some(stamp) = DateTime::from_timestamp_millis(created_at) else {
        return PostTime::default();
    };
    let local = stamp.with_timezone(&Local);
    PostTime {
        month: local.month() as u8,
        day: local.day() as u8,
        hour: local.hour() as u8,
        minute: local.minute() as u8,
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PostLine {
    pub id: String,
    pub author: String,
    pub body: String,
    pub time: PostTime,
    pub initials: String,
    pub replies: i32,
    pub mine: bool,
    pub pinned: bool,
    pub edited: bool,
    pub system: bool,
    pub files: Vec<FileInfo>,
    pub reactions: Vec<ReactionCount>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Snapshot {
    pub workspace_withheld: bool,
    pub local_editor: Option<(Destination, Draft)>,
    pub sidebar_categories: sidebar_categories::Panel,
    pub forward: forward::Panel,
    pub posting: posting_access::Restrictions,
    pub draft_panel: drafts_panel::Panel,
    pub retained_drafts: retained_drafts::Panel,
    pub epoch: u64,
    pub intent: u64,
    pub history_address: Option<crate::navigation_history::Address>,
    pub history_finished: bool,
    pub thread_revision: u64,
    pub post_revision: u64,
    pub visible_post_revision: u64,
    pub membership_revision: u64,
    pub(crate) notification_access: Option<crate::notifications::AccessRevision>,
    // A navigation may already have switched the controller to a different
    // team while the old team is still visible. Carry explicit room denials
    // independently of the current team's directory.
    pub denied_rooms: Arc<HashMap<String, String>>,
    pub post_access_online: bool,
    pub history_visible: bool,
    pub history_loading: bool,
    pub history_label: String,
    pub history_can_load: bool,
    pub signed_in: bool,
    pub resumed_remembered: Option<SessionHandle>,
    pub busy: bool,
    pub mfa_required: bool,
    pub account: String,
    pub server: String,
    pub team: String,
    pub channel: String,
    pub channel_panel: channel_directory::Panel,
    pub status: String,
    pub error: String,
    pub selection: Selection,
    pub teams: Vec<(String, String)>,
    pub rooms: Vec<RoomLine>,
    pub favorites: Vec<String>,
    pub can_favorite: bool,
    pub selected_favorite: bool,
    pub favorite_pending: bool,
    pub posts: Vec<PostLine>,
    pub replies: Vec<PostLine>,
    pub draft: Draft,
    pub reply_draft: Draft,
    pub thread_parent: Option<PostLine>,
    pub draft_files: Vec<FileInfo>,
    pub reply_files: Vec<FileInfo>,
    pub draft_uploading: bool,
    pub reply_uploading: bool,
    pub draft_upload: Option<UploadStatus>,
    pub reply_upload: Option<UploadStatus>,
    pub cancelled_upload: Option<u64>,
    pub channel_delivery: DeliveryState,
    pub thread_delivery: DeliveryState,
    pub recent_emoji: Vec<String>,
}

type Result<T> = std::result::Result<T, Error>;

struct Directory {
    teams: Vec<Team>,
    selected: String,
    rooms: Vec<Room>,
}

struct OriginalRequest {
    epoch: u64,
    foreground_generation: u64,
    membership: u64,
    intent: u64,
    id: String,
    include_thread: bool,
    retried: bool,
}

struct SidebarTarget {
    intent: u64,
    team: String,
    // Once the server rejects the selection, leave the editor empty until
    // the user chooses another destination, even if the room reappears.
    room: Option<String>,
}

enum Job {
    SidebarCategories(sidebar_categories::Completion),
    Forward(forward::Completion),
    DraftPanel(drafts_panel::Completion),
    RetainedDraft(u64, u64, Result<bool>),
    RestoreRetainedDraft(
        retained_drafts::RestoreRequest,
        retained_drafts::RestoreBeforeWrite,
        Result<bool>,
    ),
    ConfirmRetainedRestore(retained_drafts::RestoreRequest, bool),
    UnavailableRetainedDraft(u64, u64, Result<Option<retained_drafts::RetainedAddress>>),
    Channel(channel_directory::Completion),
    Auth(u64, Result<Client>, Option<Resume>, Option<SignInAttempt>),
    TeamsRemoved(u64, u64, Vec<Team>, String),
    Directory(u64, u64, Result<Directory>),
    Favorites(u64, u64, String, Result<Vec<String>>),
    Favorite(u64, u64, String, String, Result<Vec<String>>),
    View {
        epoch: u64,
        intent: u64,
        generation: u64,
        revision: u64,
        selection: Selection,
        posts: Result<(Vec<Post>, bool)>,
        replies: Option<Result<Vec<Post>>>,
    },
    Older(u64, u64, u64, Selection, String, usize, Result<Vec<Post>>),
    Read(u64, u64, Result<()>),
    PostingAccess(
        posting_access::Check,
        Option<mm_client::ChannelPostingAccess>,
    ),
    Unread(u64, u64, String, Result<()>),
    Original(OriginalRequest, Result<Box<(Directory, OpenOriginal)>>),
    OriginalMembershipMissing {
        request: OriginalRequest,
        room: String,
        team: String,
        stamp: channel_directory::MembershipAddStamp,
    },
    History(navigation_history::Completion),
    Upload(u64, u64, String, std::result::Result<FileInfo, FileError>),
    DraftFiles(AttachmentCheck, Result<Vec<Option<FileInfo>>>),
    Download(downloads::Completion),
    Delivery(u64, Destination, String, Result<Option<Post>>, bool),
}

#[derive(Default)]
struct ReadOrder {
    // Deliberate unread persists through refreshes, thread switches and new
    // posts in the same conversation visit, but not a later return to it.
    unread_visit: Option<String>,
    pending_unread: Option<(String, String)>,
}

impl ReadOrder {
    fn request_unread(&mut self, room: String, post: String) -> bool {
        if self.pending_unread.is_some() {
            return false;
        }
        self.unread_visit = Some(room.clone());
        self.pending_unread = Some((room, post));
        true
    }

    fn observe_room(&mut self, room: Option<&str>) {
        if self.unread_visit.as_deref() != room {
            self.unread_visit = None;
        }
    }

    fn next_unread(&mut self, receipt_in_flight: bool) -> Option<(String, String)> {
        if receipt_in_flight {
            return None;
        }
        self.pending_unread.take()
    }

    fn blocks_auto_read(&self, room: &str) -> bool {
        self.pending_unread.is_some() || self.unread_visit.as_deref() == Some(room)
    }
}

#[derive(Default)]
struct History {
    room: Option<String>,
    requested: usize,
    end: bool,
    error: bool,
    sequence: u64,
    job: Option<AbortHandle>,
}

impl History {
    fn cancel(&mut self) {
        self.sequence = self.sequence.wrapping_add(1);
        if let Some(job) = self.job.take() {
            job.abort();
        }
    }

    fn reset(&mut self, room: Option<String>) {
        self.cancel();
        *self = Self {
            room,
            requested: HISTORY_PAGE,
            sequence: self.sequence,
            ..Self::default()
        };
    }
}

fn merge_older(current: &mut Vec<Post>, mut older: Vec<Post>, room: &str) -> usize {
    let Some(cursor) = current.first() else {
        return 0;
    };
    let mut seen: HashSet<_> = current.iter().map(|post| post.id.clone()).collect();
    let remaining = HISTORY_MAX.saturating_sub(current.len());
    // Server-side before() may include the cursor or overlapping rows. Never
    // accept these or rows on the newer side of the existing page.
    older.retain(|post| {
        post.channel_id == room
            && post.root_id.is_empty()
            && (post.created_at, &post.id) < (cursor.created_at, &cursor.id)
            && seen.insert(post.id.clone())
    });
    older.sort_unstable_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
    if older.len() > remaining {
        older.drain(..older.len() - remaining);
    }
    let added = older.len();
    if added > 0 {
        older.append(current);
        *current = older;
    }
    added
}

struct ExpiredDraftWrites {
    binding: Option<RuntimeBinding>,
    continuity: Option<runtime::RetainedContinuity>,
    epoch: u64,
    store: Option<LocalState>,
    writer: Option<DraftWriter>,
    fence: Option<std::sync::mpsc::Receiver<DraftFence>>,
    edits: HashMap<Destination, (String, Option<Draft>)>,
    display: Option<ExpiredDisplay>,
    late: HashMap<Destination, Draft>,
}

struct ExpiredDisplay {
    frame: Arc<draft_handoff::Frame>,
    revisions: HashMap<Destination, u64>,
}

// Recovery stays private to the controller until an account-scoped recovery
// action can prove access. It never feeds workspace entries or the new writer.
struct RetainedDraftInput {
    binding: RuntimeBinding,
    continuity: Option<runtime::RetainedContinuity>,
    epoch: u64,
    edits: HashMap<Destination, Draft>,
    restore_receipts: HashMap<Destination, runtime::RetainedRestoreReceipt>,
}

impl ExpiredDraftWrites {
    fn receive_display(&mut self) -> bool {
        if let Some(display) = &self.display {
            let Some(edits) = display.frame.final_edits() else {
                return false;
            };
            self.late.extend(edits.iter().filter_map(|(key, draft)| {
                let accepted = display.revisions.get(key)?;
                (draft.edit > *accepted).then(|| (key.clone(), draft.clone()))
            }));
            self.display = None;
        }
        true
    }

    fn save(&mut self) -> DraftFence {
        if let Some(writer) = self.writer.as_ref() {
            if self.fence.is_none() {
                self.fence = writer.request_fence();
            }
            let Some(fence) = self.fence.as_ref() else {
                return DraftFence::Retry;
            };
            match fence.recv_timeout(Duration::from_millis(100)) {
                Ok(result) => {
                    self.fence = None;
                    match result {
                        DraftFence::Saved => {}
                        DraftFence::Retry => return DraftFence::Retry,
                        DraftFence::AccountErased(queued) => return self.capture(queued),
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => return DraftFence::Retry,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    self.fence = None;
                    return DraftFence::Retry;
                }
            }
        }
        let mut erased = false;
        if let Some(store) = self.store.as_mut() {
            self.edits.retain(|key, (original, draft)| {
                let Some(draft) = draft.as_ref().filter(|_| !erased) else {
                    return true;
                };
                match store.try_recover_draft(&key.room, key.root.as_deref(), original, &draft.text)
                {
                    Ok(true) => false,
                    Err(local_state::Error::AccountErased) => {
                        erased = true;
                        true
                    }
                    _ => true,
                }
            });
        }
        if erased {
            self.capture(HashMap::new())
        } else if self.edits.is_empty() {
            DraftFence::Saved
        } else {
            DraftFence::Retry
        }
    }

    fn capture(&self, mut queued: HashMap<Destination, Draft>) -> DraftFence {
        for (key, (_, draft)) in &self.edits {
            if let Some(draft) = draft
                && queued
                    .get(key)
                    .is_none_or(|current| draft.edit >= current.edit)
            {
                queued.insert(key.clone(), draft.clone());
            }
        }
        DraftFence::AccountErased(queued)
    }

    fn finish(mut self, mode: crate::draft_io::ExitMode) -> bool {
        if mode == crate::draft_io::ExitMode::DiscardUnwritten {
            if let Some(writer) = self.writer.take() {
                writer.discard_without_waiting();
            }
            return true;
        }
        let stopped = self.writer.take().is_none_or(|writer| writer.finish(mode));
        stopped
            && self.receive_display()
            && self.late.is_empty()
            && matches!(self.save(), DraftFence::Saved)
    }
}

enum SessionRetirement {
    SignOut {
        binding: RuntimeBinding,
        unlink_confirmed: bool,
    },
    Expired(RuntimeBinding),
    RejectedResume(SessionHandle),
}

struct ForegroundNavigation {
    epoch: u64,
    intent: u64,
    command: Command,
    original_source_room: Option<String>,
}

struct Controller {
    client: Option<Client>,
    store: Option<LocalState>,
    recent_emoji: Vec<String>,
    writer: Option<DraftWriter>,
    writer_continuity: Option<runtime::RetainedContinuity>,
    expired_draft_writes: Option<ExpiredDraftWrites>,
    retained_draft_inputs: Vec<RetainedDraftInput>,
    retained_review: retained_drafts::ReviewState,
    draft_display: draft_handoff::DraftDisplay,
    unwritten_edits: HashMap<Destination, String>,
    unreadable_drafts: HashSet<Destination>,
    storage_failed: bool,
    session: Option<RuntimeBinding>,
    retirement: Option<SessionRetirement>,
    uncertain_commit: Option<RuntimeBinding>,
    logout: Option<tokio::task::JoinHandle<bool>>,
    io_errors: mpsc::UnboundedSender<u64>,
    workspace: Workspace,
    epoch: u64,
    jobs: JoinSet<Job>,
    live: Option<mpsc::Receiver<LiveEvent>>,
    notification_events: Option<mpsc::Sender<(u64, u64, mm_client::NotificationEvent)>>,
    live_online: bool,
    connected: bool,
    thread_revision: u64,
    post_revision: u64,
    visible_post_revision: u64,
    membership_revision: u64,
    notification_access: crate::notifications::AccessRevision,
    active_context: Option<String>,
    history_result: Option<(u64, Option<crate::navigation_history::Address>)>,
    history_read: Option<navigation_history::Pending>,
    open_job: Option<AbortHandle>,
    // A visible sidebar can still belong to the previous team while a
    // notification lookup supersedes an in-flight team switch.
    sidebar_target: Option<SidebarTarget>,
    slot: ClientSlot,
    navigation: Navigation,
    intent: u64,
    posting_visibility: posting_access::Visibility,
    posting_access: posting_access::State,
    visibility: Visibility,
    attachments: HashMap<Destination, Vec<FileInfo>>,
    restored_files: HashMap<Destination, Option<draft_attachments::CheckedAttachments>>,
    attachment_checks: HashSet<Destination>,
    uploads: Uploads,
    downloads: downloads::Downloads,
    view_generation: Arc<AtomicU64>,
    view_ready: Option<Selection>,
    reconnect_pending: bool,
    reconnect_editor: Option<(u64, Selection)>,
    receipt_job: Option<AbortHandle>,
    receipt_drained: Option<tokio::sync::oneshot::Receiver<()>>,
    receipt_generation: u64,
    foreground: bool,
    managed_runtime: bool,
    awaiting_foreground_directory: bool,
    foreground_navigation: Option<ForegroundNavigation>,
    read_order: ReadOrder,
    root_post: Option<Post>,
    auth_busy: bool,
    resume_attempted: bool,
    first_manual_add: bool,
    mfa_attempt: Option<Arc<SignInAttempt>>,
    directory_id: u64,
    channels: channel_directory::State,
    draft_panel: drafts_panel::State,
    forward: forward::State,
    directory_job: Option<AbortHandle>,
    sidebar_categories: sidebar_categories::State,
    favorites: Option<Vec<String>>,
    favorites_job: Option<AbortHandle>,
    favorites_generation: u64,
    favorite_pending: bool,
    view_job: Option<AbortHandle>,
    view_revision: u64,
    view_membership: u64,
    rebased_view: Option<(u64, u64)>,
    deferred_view: Option<Box<Job>>,
    history: History,
    next_directory: Instant,
    next_view: Instant,
    view_dirty: bool,
    receipt_needs_refresh: bool,
    directory_dirty: bool,
    mark_read: Option<(String, String)>,
    denied: Arc<HashMap<String, String>>,
    status: String,
    error: String,
    read_error: String,
    storage_error: String,
    owner_handoff_warning: bool,
    delivery_errors: HashMap<Destination, String>,
}

impl Default for Controller {
    fn default() -> Self {
        Self {
            client: None,
            store: None,
            recent_emoji: Vec::new(),
            writer: None,
            writer_continuity: None,
            expired_draft_writes: None,
            retained_draft_inputs: Vec::new(),
            retained_review: retained_drafts::ReviewState::default(),
            draft_display: draft_handoff::DraftDisplay::default(),
            unwritten_edits: HashMap::new(),
            unreadable_drafts: HashSet::new(),
            storage_failed: false,
            session: None,
            retirement: None,
            uncertain_commit: None,
            logout: None,
            io_errors: mpsc::unbounded_channel().0,
            workspace: Workspace::default(),
            epoch: 0,
            jobs: JoinSet::new(),
            live: None,
            notification_events: None,
            live_online: false,
            connected: false,
            thread_revision: 0,
            post_revision: 0,
            visible_post_revision: 0,
            membership_revision: 0,
            notification_access: Default::default(),
            active_context: None,
            history_result: None,
            history_read: None,
            open_job: None,
            sidebar_target: None,
            slot: ClientSlot::default(),
            navigation: Navigation::default(),
            intent: 0,
            visibility: Visibility::default(),
            posting_visibility: posting_access::Visibility::default(),
            posting_access: posting_access::State::default(),
            attachments: HashMap::new(),
            restored_files: HashMap::new(),
            attachment_checks: HashSet::new(),
            uploads: Uploads::default(),
            downloads: downloads::Downloads::default(),
            view_generation: Arc::default(),
            view_ready: None,
            reconnect_pending: false,
            reconnect_editor: None,
            receipt_job: None,
            receipt_drained: None,
            receipt_generation: 0,
            foreground: true,
            managed_runtime: false,
            awaiting_foreground_directory: false,
            foreground_navigation: None,
            read_order: ReadOrder::default(),
            root_post: None,
            auth_busy: false,
            resume_attempted: false,
            first_manual_add: false,
            mfa_attempt: None,
            directory_id: 0,
            channels: channel_directory::State::default(),
            draft_panel: drafts_panel::State::default(),
            forward: forward::State::default(),
            directory_job: None,
            sidebar_categories: sidebar_categories::State::default(),
            favorites: None,
            favorites_job: None,
            favorites_generation: 0,
            favorite_pending: false,
            view_job: None,
            view_revision: 0,
            view_membership: 0,
            rebased_view: None,
            deferred_view: None,
            history: History::default(),
            next_directory: Instant::now(),
            next_view: Instant::now(),
            view_dirty: false,
            receipt_needs_refresh: false,
            directory_dirty: false,
            mark_read: None,
            denied: Arc::default(),
            status: String::new(),
            error: String::new(),
            read_error: String::new(),
            storage_error: String::new(),
            owner_handoff_warning: false,
            delivery_errors: HashMap::new(),
        }
    }
}

pub(crate) async fn run(
    mut commands: mpsc::UnboundedReceiver<Command>,
    mut publish: impl FnMut(Arc<Snapshot>) + Send,
    slot: ClientSlot,
    navigation: Navigation,
    visibility: Visibility,
    posting_visibility: posting_access::Visibility,
    draft_display: draft_handoff::DraftDisplay,
    notification_events: mpsc::Sender<(u64, u64, mm_client::NotificationEvent)>,
) -> Option<runtime::TransferredOwner> {
    let (io_errors, mut failed_saves) = mpsc::unbounded_channel();
    let mut controller = Controller {
        io_errors,
        slot,
        navigation,
        visibility,
        posting_visibility,
        draft_display,
        notification_events: Some(notification_events),
        ..Controller::default()
    };
    let mut last = None;
    let mut timer = interval(Duration::from_secs(1));
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        let changed = tokio::select! {
            command = commands.recv() => match command {
                stop @ (None | Some(Command::Shutdown(_))) => {
                    controller.stop_jobs_for_exit().await;
                    let mode = match stop {
                        Some(Command::Shutdown(mode)) => mode,
                        _ => crate::draft_io::ExitMode::Save,
                    };
                    if let Some(writer) = controller.writer.take()
                        && !writer.finish(mode)
                    {
                        eprintln!("A draft write failed during shutdown.");
                    }
                    if let Some(writes) = controller.expired_draft_writes.take()
                        && !writes.finish(mode)
                    {
                        eprintln!("A draft from the expired session could not be saved.");
                    }
                    controller.await_logout_for_exit().await;
                    return None;
                },
                Some(Command::DescribeOwner(epoch, reply)) => {
                    let _ = reply.send(controller.describe_owner(epoch));
                    false
                },
                Some(Command::TransferOwner(expected, startup, reply)) => {
                    if reply.is_closed()
                        || !matches!(controller.describe_owner(expected.epoch),
                            Some(runtime::OwnerRoute::Remembered(current)) if current == expected)
                    {
                        let _ = reply.send(OwnerTransferReply::Retained);
                        continue;
                    }
                    let prepared = startup.as_deref().map_or(OwnerTransferReply::Accepted, |index| {
                        controller.prepare_owner_handoff(&expected.handle, index)
                    });
                    if prepared != OwnerTransferReply::Accepted {
                        let _ = reply.send(prepared);
                        controller.reconcile_presentation();
                        let view = Arc::new(controller.snapshot());
                        last = Some(view.clone());
                        publish(view);
                        continue;
                    }
                    commands.close();
                    while let Ok(command) = commands.try_recv() {
                        match &command {
                            Command::Edit(epoch, ..) if *epoch == expected.epoch => controller.command(command),
                            Command::PostChanged(..) | Command::MissingMembership { .. }
                            | Command::ReactionEmojiUsed(..) => controller.command(command),
                            _ => {}
                        }
                    }
                    let owner = runtime::TransferredOwner::take(controller, failed_saves, expected).await;
                    let _ = reply.send(OwnerTransferReply::Accepted);
                    return Some(owner);
                },
                Some(command) => { controller.command(command); true }
            },
            changed = controller.advance(&mut failed_saves, &mut timer) => changed,
        };
        if changed {
            controller.reconcile_presentation();
            let view = controller.snapshot();
            if last.as_deref() != Some(&view) {
                let view = Arc::new(view);
                publish(Arc::clone(&view));
                last = Some(view);
            }
        }
    }
}

const OWNER_HANDOFF_WARNING: &str =
    "Couldn’t confirm workspace handoff. The current workspace is still open.";

impl Controller {
    fn prepare_owner_handoff(
        &mut self,
        handle: &SessionHandle,
        startup: &local_state::SessionIndex,
    ) -> OwnerTransferReply {
        let saved = self.drafts_ready_for_exit_with(|writer| {
            writer.request_fence().is_some_and(|fence| {
                matches!(
                    fence.recv_timeout(Duration::from_millis(100)),
                    Ok(DraftFence::Saved)
                )
            })
        });
        let index = open_sessions().and_then(|sessions| sessions.index());
        if let Ok(index) = &index {
            if !index.profiles.contains(handle) {
                // Keep the legacy queue open for sign-in without unlinking the new generation.
                let _ = self.retire_expired_view();
                self.error =
                    "The saved sign-in changed. Sign in again to continue your drafts.".into();
                return OwnerTransferReply::Retained;
            }
            if saved
                && index.active.as_ref() == Some(handle)
                && same_startup_selection(startup, index)
            {
                self.owner_handoff_warning = false;
                return OwnerTransferReply::Accepted;
            }
        }
        self.owner_handoff_warning = true;
        if index.is_err() && saved {
            OwnerTransferReply::CatalogUnavailable
        } else {
            OwnerTransferReply::Retained
        }
    }

    async fn advance(
        &mut self,
        failed_saves: &mut mpsc::UnboundedReceiver<u64>,
        timer: &mut tokio::time::Interval,
    ) -> bool {
        tokio::select! {
            result = async { self.logout.as_mut().unwrap().await }, if self.logout.is_some() => {
                self.complete_logout(result.unwrap_or(false));
                true
            }
            job = self.jobs.join_next(), if !self.jobs.is_empty() => {
                if let Some(Ok(job)) = job { self.complete(job); }
                true
            }
            event = async {
                match self.live.as_mut() {
                    Some(receiver) => receiver.recv().await,
                    None => pending().await,
                }
            } => self.live_event(event),
            error = failed_saves.recv() => {
                if error == Some(self.epoch) {
                    self.storage_error =
                        "Couldn’t save a draft to disk. The text is still in the editor.".into();
                    true
                } else {
                    false
                }
            }
            _ = timer.tick() => {
                self.tick();
                false
            }
        }
    }

    fn reconcile_presentation(&mut self) {
        self.cancel_inaccessible_upload();
        self.close_channel_panel_if_moved();
        self.reconcile_sidebar_categories();
        self.reconcile_draft_panel();
        self.reconcile_retained_drafts();
        self.reconcile_forward();
        if self.foreground {
            self.restore_visible_attachments();
        }
    }

    fn command(&mut self, command: Command) {
        match command {
            Command::CheckDrafts(response) => {
                let _ = response.send(self.drafts_ready_for_exit());
            }
            Command::RetainedDraft(epoch, intent, action) => {
                self.retained_draft_action(epoch, intent, action);
            }
            Command::Forward(action) => self.forward_action(action),
            Command::DraftPanel(epoch, intent, action) => {
                self.draft_panel_action(epoch, intent, action)
            }
            Command::Resume
                if self.logout.is_none()
                    && self.client.is_none()
                    && !self.auth_busy
                    && !self.resume_attempted
                    && self.mfa_attempt.is_none() =>
            {
                if !self.ready_for_authentication() {
                    return;
                }
                self.resume_attempted = true;
                match open_sessions().and_then(|sessions| sessions.prepare_resume()) {
                    Ok(Some(resume)) => {
                        let epoch = self.begin_auth("Restoring session…");
                        self.jobs.spawn(async move {
                            let saved = resume.saved();
                            let result = Client::resume_saved(
                                &saved.server,
                                &saved.token,
                                &saved.user_id,
                                saved.login_session,
                            )
                            .await;
                            Job::Auth(epoch, result, Some(resume), None)
                        });
                    }
                    Ok(None) => {}
                    Err(_) => {
                        self.error =
                            "Couldn’t read the saved session. You can sign in again.".into()
                    }
                }
            }
            Command::Login {
                server,
                login,
                secret,
            } if self.client.is_none() && !self.auth_busy && self.mfa_attempt.is_none() => {
                if !self.ready_for_authentication() {
                    return;
                }
                let epoch = self.begin_auth("Signing in…");
                self.first_manual_add = !self.managed_runtime
                    && open_sessions()
                        .and_then(|sessions| sessions.index())
                        .is_ok_and(|index| Self::empty_startup_catalog(&index));
                self.jobs.spawn(async move {
                    let (result, attempt) = SignInAttempt {
                        server,
                        login,
                        secret,
                    }
                    .password()
                    .await;
                    Job::Auth(epoch, result, None, attempt)
                });
            }
            Command::Verify(epoch, code) if self.epoch == epoch && !self.auth_busy => {
                let Some(attempt) = self.mfa_attempt.clone() else {
                    return;
                };
                self.auth_busy = true;
                self.error.clear();
                self.status = "Verifying code…".into();
                self.jobs.spawn(async move {
                    let result = attempt.verify(&code).await;
                    Job::Auth(epoch, result, None, None)
                });
            }
            Command::CancelVerification(epoch)
                if self.epoch == epoch && !self.auth_busy && self.mfa_attempt.is_some() =>
            {
                self.reset();
            }
            Command::SelectTeam(epoch, intent, id) if self.accept_navigation(epoch, intent) => {
                self.select_team(id)
            }
            Command::SelectRoom(epoch, intent, team, id)
                if self.accept_navigation(epoch, intent) =>
            {
                if self.workspace.selection.team == team && !self.workspace.rooms.is_empty() {
                    self.select_room(id);
                } else if self.workspace.teams.iter().any(|entry| entry.id == team)
                    && !self.denied.contains_key(&id)
                {
                    // Recheck the exact team and channel through a fresh directory.
                    // Never install a cached row as authorization for a new view.
                    self.sidebar_target = Some(SidebarTarget {
                        intent,
                        team: team.clone(),
                        room: Some(id),
                    });
                    if self.workspace.selection.team == team {
                        self.invalidate_directory();
                        self.refresh_directory();
                    } else {
                        self.select_team(team);
                    }
                } else {
                    self.error = "This conversation is no longer available.".into();
                }
            }
            Command::OpenThread(epoch, intent, room, root)
                if self.accept_navigation(epoch, intent) =>
            {
                self.open_thread(&room, root)
            }
            Command::CloseThread(epoch, intent, root) if self.accept_navigation(epoch, intent) => {
                if self.workspace.selection.root.as_deref() == Some(&root) {
                    self.workspace.select_thread(None);
                    self.restart_view();
                }
            }
            Command::OpenOriginal(epoch, intent, id, thread) if self.current(epoch) => {
                self.open_original(intent, id, thread)
            }
            Command::OpenFollowedThread {
                epoch,
                intent,
                source,
                root,
            } if self.current(epoch) => {
                if self.workspace.selection.matches(&source)
                    && source
                        .room
                        .as_ref()
                        .is_none_or(|room| !self.denied.contains_key(room))
                {
                    self.open_original(intent, root, true);
                } else {
                    // A stale click still advanced the shared intent. Allow
                    // the current room's refresh to finish under that intent.
                    self.cancel_pending_navigation(epoch, intent);
                }
            }
            Command::CancelPendingNavigation {
                epoch,
                intent,
                reply,
            } => {
                let ready = self.cancel_pending_navigation(epoch, intent)
                    && self.current(epoch)
                    && (!self.managed_runtime || self.foreground_ready());
                let _ = reply.send(ready.then(|| self.snapshot()));
            }
            Command::VisitHistory(epoch, intent, address, anchor) if self.current(epoch) => {
                self.open_history(intent, address, anchor)
            }
            Command::Channel(epoch, intent, action) => self.channel_action(epoch, intent, action),
            Command::PostChanged(epoch, change) if self.current(epoch) => {
                self.apply_post_change(change);
            }
            Command::ReactionEmojiUsed(epoch, id, glyph) if self.current(epoch) => {
                let accessible = self
                    .workspace
                    .posts
                    .iter()
                    .chain(&self.workspace.replies)
                    .chain(&self.root_post)
                    .any(|post| post.id == id && self.can_remember_emoji_in(&post.channel_id));
                if accessible {
                    self.remember_emoji(&[glyph]);
                }
            }
            Command::SidebarCategories(epoch, team, action) => {
                self.sidebar_categories_action(epoch, team, action);
            }
            Command::SetFavorite(epoch, team, room, favorite) if self.current(epoch) => {
                self.set_favorite(team, room, favorite);
            }
            Command::MarkUnread(epoch, room, post) if self.current(epoch) => {
                self.request_unread(room, post);
            }
            Command::PickAttachments(scope, selection) => self.queue_attachments(scope, selection),
            Command::MissingMembership { epoch, team, room }
                if self.current(epoch)
                    && !room.is_empty()
                    && team.as_ref().is_none_or(|team| !team.is_empty())
                    && !self.denied.contains_key(&room) =>
            {
                // A gallery or search request can outlive its popup and overlap a rejoin.
                // Hide the channel first and require a new proof before release.
                let team = team
                    .or_else(|| {
                        self.workspace
                            .rooms
                            .iter()
                            .any(|row| row.id == room)
                            .then(|| self.workspace.selection.team.clone())
                    })
                    .unwrap_or_default();
                self.reject_room_membership(&room, &team, None);
            }
            Command::CancelUpload(scope, id) => self.cancel_upload(scope, id),
            Command::RemoveAttachment(epoch, key, id) if self.current(epoch) => {
                self.remove_attachment(&key, &id);
            }
            Command::Download(epoch, key, id, path) if self.current(epoch) => {
                self.download(key, id, path)
            }
            Command::Discard(epoch, key, id) if self.current(epoch) => self.discard(key, &id),
            Command::CheckDelivery(epoch, key, id) if self.current(epoch) => {
                if self
                    .workspace
                    .selection
                    .destination(key.root.is_some())
                    .as_ref()
                    == Some(&key)
                    && self
                        .workspace
                        .drafts
                        .attempts
                        .get(&key)
                        .is_some_and(|attempt| attempt.id == id)
                {
                    self.recover(key);
                }
            }
            Command::Notice(epoch, error) if self.current(epoch) => self.error = error,
            Command::Edit(epoch, key, draft) if self.current(epoch) => self.edit(&key, draft),
            Command::Send(epoch, key, draft, file_ids) if self.current(epoch) => {
                self.send(key, draft, file_ids)
            }
            Command::LoadOlder(epoch) if self.current(epoch) => self.load_older(),
            Command::RefreshPosting(address) => self.refresh_posting_access(address),
            Command::Refresh(epoch) if self.current(epoch) => {
                self.posting_access.invalidate();
                self.error.clear();
                self.restored_files
                    .values_mut()
                    .for_each(|visit| *visit = None);
                self.directory_dirty = true;
                self.view_dirty = true;
                self.tick();
                self.reconcile();
            }
            Command::SignOut(epoch) if self.current(epoch) => self.sign_out(),
            _ => {}
        }
    }

    fn current(&self, epoch: u64) -> bool {
        self.epoch == epoch && self.client.is_some()
    }

    fn cancel_pending_navigation(&mut self, epoch: u64, intent: u64) -> bool {
        if !self.foreground || intent <= self.intent {
            return false;
        }
        let deferred = self.deferred_view.take();
        if !self.accept_navigation(epoch, intent) {
            self.deferred_view = deferred;
            return false;
        }
        // The channel refresh belongs to the confirmed selection, separately
        // from the unfinished navigation. Keep its revision and access fences.
        if self.view_job.is_some() || deferred.is_some() {
            self.rebased_view = Some((self.view_revision, intent));
        }
        if let Some(view) = deferred {
            self.complete(*view);
        }
        true
    }

    fn accept_navigation(&mut self, epoch: u64, intent: u64) -> bool {
        if !self.current(epoch) || self.navigation.load(Ordering::Acquire) != intent {
            return false;
        }
        if let Some(job) = self.open_job.take() {
            job.abort();
        }
        self.history_read = None;
        self.sidebar_target = None;
        self.posting_access.invalidate();
        self.view_dirty |= self.deferred_view.take().is_some();
        self.intent = intent;
        true
    }

    fn begin_auth(&mut self, status: &str) -> u64 {
        self.reset();
        self.auth_busy = true;
        self.status = status.into();
        self.epoch
    }

    fn reset(&mut self) {
        self.reconnect_pending = false;
        self.reconnect_editor = None;
        // A notification may already hold a snapshot after checking the client slot.
        // Retire that snapshot's delivery gate before clearing or reusing the slot.
        std::mem::take(&mut self.notification_access).retire();
        self.first_manual_add = false;
        self.retained_review = retained_drafts::ReviewState::default();
        self.forward.close();
        self.posting_access.invalidate();
        self.close_draft_panel();
        self.foreground_navigation = None;
        self.epoch += 1;
        self.intent = self.navigation.load(Ordering::Acquire);
        self.jobs.abort_all();
        self.downloads.cancel_all();
        self.live = None;
        self.client = None;
        self.session = None;
        self.store = None;
        self.recent_emoji.clear();
        self.writer = None;
        self.writer_continuity = None;
        self.unwritten_edits.clear();
        self.unreadable_drafts.clear();
        self.storage_failed = false;
        self.auth_busy = false;
        self.mfa_attempt = None;
        self.live_online = false;
        self.connected = false;
        self.active_context = None;
        self.history_result = None;
        self.history_read = None;
        self.open_job = None;
        self.sidebar_target = None;
        self.receipt_job = None;
        if !self.managed_runtime {
            self.receipt_drained = None;
        }
        self.read_order = ReadOrder::default();
        self.view_generation.fetch_add(1, Ordering::AcqRel);
        self.view_ready = None;
        self.attachments.clear();
        self.restored_files.clear();
        self.attachment_checks.clear();
        self.uploads = Uploads::default();
        self.root_post = None;
        *self.slot.lock().unwrap() = None;
        *self.visibility.lock().unwrap() = None;
        self.directory_job = None;
        self.sidebar_categories.retire();
        self.favorites = None;
        self.favorites_job = None;
        self.favorite_pending = false;
        self.channels = channel_directory::State::default();
        self.view_job = None;
        self.rebased_view = None;
        self.deferred_view = None;
        self.history.reset(None);
        self.directory_dirty = false;
        self.view_dirty = false;
        self.receipt_needs_refresh = false;
        self.mark_read = None;
        self.denied = Arc::default();
        self.workspace = Workspace::default();
        self.status.clear();
        self.error.clear();
        self.read_error.clear();
        self.storage_error.clear();
        self.owner_handoff_warning = false;
        self.delivery_errors.clear();
    }

    fn sign_out(&mut self) {
        let Some(client) = self.client.take() else {
            return;
        };
        let Some(binding) = self.session.take() else {
            self.reset();
            self.error = "Couldn’t confirm the local sign-out.".into();
            return;
        };
        if let Some(writer) = self.writer.take() {
            writer.discard_without_waiting();
        }
        self.reset();
        self.retirement = Some(SessionRetirement::SignOut {
            binding,
            unlink_confirmed: false,
        });
        let removal = self.retry_session_removal();
        if removal == Some(SessionRemoval::Stale) {
            self.status = "The local sign-in is no longer current.".into();
        } else if client.is_login_session() {
            // The one bounded logout belongs to this explicit action and its
            // original token. Retrying local cleanup never enqueues it again.
            self.auth_busy = true;
            self.status = "Signing out on the server…".into();
            self.logout = Some(tokio::spawn(async move {
                client.logout_current_login().await.is_ok()
            }));
        } else if removal.is_some() {
            self.status = "Local sign-out only. The server token was left unchanged.".into();
        }
    }

    async fn await_logout_for_exit(&mut self) {
        // A quick quit must wait for the bounded request, including when
        // the local index was unavailable at explicit sign-out.
        if let Some(job) = self.logout.take() {
            let _ = job.await;
        }
    }

    fn complete_logout(&mut self, confirmed: bool) {
        self.logout = None;
        self.auth_busy = false;
        self.status = if confirmed {
            if matches!(
                self.retirement,
                Some(SessionRetirement::SignOut {
                    unlink_confirmed: false,
                    ..
                })
            ) {
                "The server session ended. Local sign-out is still pending."
            } else {
                "Server confirmed sign-out."
            }
        } else {
            "Couldn’t confirm sign-out. The server session may still be active."
        }
        .into();
    }

    fn retry_session_removal(&mut self) -> Option<SessionRemoval> {
        let Some(retirement) = self.retirement.as_ref() else {
            return Some(SessionRemoval::Removed);
        };
        let explicit = matches!(retirement, SessionRetirement::SignOut { .. });
        let result = open_sessions().and_then(|sessions| match retirement {
            SessionRetirement::SignOut { binding, .. } => sessions.sign_out(binding),
            SessionRetirement::Expired(binding) => sessions
                .expire(binding)
                .map(|removed| removed.unwrap_or(SessionRemoval::Removed)),
            SessionRetirement::RejectedResume(handle) => sessions.expire_saved(handle),
        });
        match result {
            Ok(removal @ (SessionRemoval::Removed | SessionRemoval::Stale)) => {
                self.retirement = None;
                Some(removal)
            }
            Ok(SessionRemoval::CleanupPending) if !explicit => {
                // Expiry has already unlinked the exact saved login. Credential
                // cleanup can be retried by the catalog without blocking login.
                self.retirement = None;
                self.error.push_str(" Saved credential cleanup is pending.");
                Some(SessionRemoval::CleanupPending)
            }
            Ok(SessionRemoval::CleanupPending) => {
                if let Some(SessionRetirement::SignOut {
                    unlink_confirmed, ..
                }) = &mut self.retirement
                {
                    *unlink_confirmed = true;
                }
                self.error =
                    "Sign-out cleanup failed. Sign in again to retry removing the saved sign-in."
                        .into();
                Some(SessionRemoval::CleanupPending)
            }
            Err(_) => {
                self.error = "Couldn’t confirm removal of the saved sign-in. Retry when local storage is available.".into();
                None
            }
        }
    }

    fn retire_expired_view(&mut self) -> Option<RuntimeBinding> {
        let binding = self.session.take();
        let display = binding
            .as_ref()
            .and_then(|_| self.draft_display.expire(self.epoch))
            .map(|frame| ExpiredDisplay {
                revisions: frame
                    .editors()
                    .map(|(key, shown)| {
                        let revision = self
                            .workspace
                            .drafts
                            .entries
                            .get(key)
                            .map_or(*shown, |draft| draft.edit.max(*shown));
                        (key.clone(), revision)
                    })
                    .collect(),
                frame,
            });
        let writes = ExpiredDraftWrites {
            continuity: self.writer_continuity.take(),
            binding: binding.clone(),
            epoch: self.epoch,
            store: self.store.take(),
            writer: self.writer.take(),
            fence: None,
            edits: std::mem::take(&mut self.unwritten_edits)
                .into_iter()
                .map(|(key, original)| {
                    let draft = self.workspace.drafts.entries.get(&key).cloned();
                    (key, (original, draft))
                })
                .collect(),
            display,
            late: HashMap::new(),
        };
        if let Some(writer) = writes.writer.as_ref() {
            writer.flush();
        }
        if writes.writer.is_some() || !writes.edits.is_empty() || writes.display.is_some() {
            self.expired_draft_writes = Some(writes);
        }
        self.reset();
        self.error = "Your session expired. Sign in again to continue your saved drafts.".into();
        if self.expired_draft_writes.is_some() {
            self.error
                .push_str(" Drafts from the expired session are still being checked.");
        }
        binding
    }

    fn expired(&mut self) {
        if let Some(binding) = self.retire_expired_view() {
            self.retirement = Some(SessionRetirement::Expired(binding));
            self.retry_session_removal();
        }
    }

    fn empty_startup_catalog(index: &local_state::SessionIndex) -> bool {
        index.profiles.is_empty() && index.active.is_none() && index.active_revision == 0
    }

    fn accept_authenticated(&mut self, client: Client, resume: Option<Resume>) {
        let manual_sign_in = resume.is_none();
        let first_manual_add = std::mem::take(&mut self.first_manual_add) && manual_sign_in;
        let Ok(sessions) = open_sessions() else {
            self.error = "Couldn’t open local sign-in storage.".into();
            return;
        };
        // A catalog that changed during authentication keeps the existing
        // manual-login route, even if the login itself succeeds.
        let first_manual_add = first_manual_add
            && sessions
                .index()
                .is_ok_and(|index| Self::empty_startup_catalog(&index));
        let binding = if let Some(resume) = resume {
            match sessions.finish_resume(resume, client.server(), &client.me().id) {
                Ok(Some(binding)) => binding,
                Ok(None) => {
                    self.error = "The saved sign-in changed. Sign in again.".into();
                    return;
                }
                Err(_) => {
                    self.error = "Couldn’t verify the selected saved sign-in.".into();
                    return;
                }
            }
        } else {
            let verified = SavedSession {
                server: client.server().into(),
                user_id: client.me().id.clone(),
                token: client.token().into(),
                login_session: client.is_login_session(),
            };
            let binding = match sessions.remember_verified(&verified, None) {
                Ok(Remember::Remembered(binding) | Remember::SessionOnly(binding)) => binding,
                Ok(Remember::Uncertain(binding)) => match sessions.resolve(&binding) {
                    Ok(true) => binding,
                    Ok(false) => {
                        self.error =
                            "The saved sign-in is no longer current. Sign in again.".into();
                        return;
                    }
                    Err(_) => {
                        self.uncertain_commit = Some(binding);
                        self.error = "Couldn’t determine whether the sign-in was saved. Retry when local storage is available.".into();
                        return;
                    }
                },
                Err(local_state::Error::SessionScopeConflict { .. }) => {
                    self.error = "This account’s saved sign-in changed. Sign in again.".into();
                    return;
                }
                Err(_) => {
                    self.error = "Couldn’t create a local sign-in binding.".into();
                    return;
                }
            };
            match sessions
                .activate(&binding)
                .or_else(|_| sessions.reconcile_activation(&binding))
            {
                Ok(Activation::Selected) => {}
                Ok(Activation::SessionOnly) => {
                    self.storage_error =
                        "Signed in for this session. The sign-in could not be saved.".into();
                }
                Ok(Activation::Stale) => {
                    self.error = "The saved sign-in selection changed. Sign in again.".into();
                    return;
                }
                Err(_) => {
                    self.uncertain_commit = Some(binding);
                    self.error = "Couldn’t confirm the local sign-in selection. Retry when local storage is available.".into();
                    return;
                }
            }
            binding
        };

        self.install_authenticated(&sessions, client, binding, manual_sign_in);
        self.first_manual_add = first_manual_add
            && self.writer.is_some()
            && self
                .session
                .as_ref()
                .and_then(Binding::remembered_handle)
                .is_some_and(|handle| {
                    sessions.index().is_ok_and(|index| {
                        index.active.as_ref() == Some(handle)
                            && index.active_revision == 1
                            && index.profiles.as_slice() == std::slice::from_ref(handle)
                    })
                });
    }

    fn install_authenticated(
        &mut self,
        sessions: &Sessions<RuntimeCatalog>,
        client: Client,
        binding: RuntimeBinding,
        manual_sign_in: bool,
    ) {
        if !binding.matches_identity(client.server(), &client.me().id) {
            self.error = "Couldn’t verify the selected saved sign-in.".into();
            return;
        }
        let store = match sessions.open_local_state(&binding) {
            Ok(Some(store)) => Some(store),
            Ok(None) => {
                self.error = "The local sign-in is no longer current. Sign in again.".into();
                return;
            }
            Err(_) if self.managed_runtime => {
                self.error = "Couldn’t open local drafts for this account.".into();
                return;
            }
            Err(_) => None,
        };
        let writer_store = if store.is_some() {
            match runtime::open_writer_state(sessions, &binding, &client) {
                Ok(Some(writer_state)) => Some(writer_state),
                Ok(None) => {
                    self.error = "The local sign-in is no longer current. Sign in again.".into();
                    return;
                }
                Err(_) if self.managed_runtime => {
                    self.error = "Couldn’t open local drafts for this account.".into();
                    return;
                }
                Err(_) => None,
            }
        } else {
            None
        };
        if !self.managed_runtime
            && !matches!(sessions.remembered_selection_is_current(&binding), Ok(true))
        {
            self.error = "Couldn’t confirm the selected saved sign-in. Sign in again.".into();
            return;
        }

        let epoch = self.epoch;
        let errors = self.io_errors.clone();
        self.writer_continuity = None;
        self.writer = writer_store.and_then(|(store, continuity)| {
            let writer = DraftWriter::start(store, move || {
                let _ = errors.send(epoch);
            })
            .ok()?;
            self.writer_continuity = continuity;
            Some(writer)
        });
        if self.writer.is_none() {
            if self.managed_runtime {
                self.error = "Couldn’t start draft storage for this account.".into();
                return;
            }
            if !self.storage_error.is_empty() {
                self.storage_error.push('\n');
            }
            self.storage_error
                .push_str("Couldn’t start draft storage. Sending is paused for this session.");
            self.storage_failed = true;
        }
        self.recent_emoji = store
            .as_ref()
            .and_then(|store| store.recent_emoji().ok())
            .unwrap_or_default();
        self.store = store;
        self.session = Some(binding);
        self.retained_review.manual_sign_in = manual_sign_in;
        if !self.managed_runtime {
            *self.slot.lock().unwrap() = Some((client.clone(), self.epoch));
        }
        self.client = Some(client);
        self.restore_attempts();
        self.status = "Connecting…".into();
        if !self.managed_runtime {
            self.start_account_feed();
            self.refresh_directory();
        }
    }

    fn start_account_feed(&mut self) {
        let Some(client) = &self.client else {
            return;
        };
        self.live = Some(client.subscribe());
        self.reconcile();
    }

    fn complete(&mut self, job: Job) {
        match job {
            Job::Forward(completion) => self.complete_forward(completion),
            Job::PostingAccess(check, access) => self.complete_posting_access(check, access),
            Job::History(completion) => self.complete_history(completion),
            Job::SidebarCategories(completion) => self.complete_sidebar_categories(completion),
            Job::DraftPanel(completion) => self.complete_draft_panel(completion),
            Job::RetainedDraft(epoch, ticket, result) => {
                self.complete_retained_draft(epoch, ticket, result);
            }
            Job::RestoreRetainedDraft(request, before_write, access) => {
                self.complete_retained_restore(request, before_write, access);
            }
            Job::ConfirmRetainedRestore(request, approved) => {
                self.confirm_retained_restore(request, approved);
            }
            Job::UnavailableRetainedDraft(epoch, ticket, result) => {
                self.complete_unavailable_retained_review(epoch, ticket, result);
            }
            Job::Channel(completion) => {
                let joined_upload_room = self
                    .upload_room()
                    .filter(|room| self.workspace.known_rooms.contains(*room))
                    .map(str::to_owned);
                self.complete_channel(completion);
                if joined_upload_room
                    .is_some_and(|room| !self.workspace.known_rooms.contains(&room))
                {
                    self.stop_room_upload();
                }
            }
            Job::Auth(epoch, result, resume, attempt) if self.epoch == epoch => {
                self.auth_busy = false;
                match result {
                    Ok(client) => {
                        self.mfa_attempt = None;
                        self.accept_authenticated(client, resume);
                    }
                    Err(error) => {
                        self.status.clear();
                        if let Some(attempt) = attempt {
                            self.mfa_attempt = Some(Arc::new(attempt));
                            return;
                        }
                        if !can_retry_mfa(error) {
                            self.mfa_attempt = None;
                        }
                        if let Some(resume) = resume
                            && error.is_unauthorized()
                        {
                            self.retirement =
                                Some(SessionRetirement::RejectedResume(resume.into_handle()));
                            self.error = "Your session expired. Sign in again to continue your saved drafts.".into();
                            self.retry_session_removal();
                        } else {
                            self.error = error.to_string();
                        }
                    }
                }
            }
            Job::Favorites(epoch, generation, team, result)
                if self.current(epoch)
                    && self.favorites_generation == generation
                    && self.workspace.selection.team == team =>
            {
                self.favorites_job = None;
                match result {
                    Ok(ids) => self.favorites = Some(ids),
                    Err(error) if error.is_unauthorized() => self.expired(),
                    Err(_) => {}
                }
            }
            Job::Favorite(epoch, membership, team, room, result) if self.current(epoch) => {
                self.favorite_pending = false;
                if matches!(&result, Err(error) if error.is_unauthorized()) {
                    self.expired();
                    return;
                }
                if self.workspace.selection.team == team {
                    match result {
                        Ok(ids) if membership == self.membership_revision => {
                            self.favorites = Some(ids);
                        }
                        Err(error) if self.workspace.selection.room.as_deref() == Some(&room) => {
                            self.error =
                                format!("Could not confirm the change to Favorites. {error}");
                        }
                        _ => {}
                    }
                }
                self.sidebar_categories.invalidate();
                self.refresh_favorites();
            }
            Job::TeamsRemoved(epoch, id, teams, selected)
                if self.current(epoch) && self.directory_id == id =>
            {
                self.retire_missing_teams(teams, selected);
            }
            Job::Directory(epoch, id, result) if self.current(epoch) && self.directory_id == id => {
                self.directory_job = None;
                match result {
                    Ok(directory) => {
                        self.awaiting_foreground_directory = false;
                        self.install_directory(directory);
                    }
                    Err(error) if status(error) == Some(401) => self.expired(),
                    Err(error) => {
                        self.read_error = error.to_string();
                        self.connection_error();
                    }
                }
            }
            Job::View {
                epoch,
                intent,
                generation,
                revision,
                selection,
                posts,
                replies,
            } if self.current(epoch)
                && generation == self.view_generation.load(Ordering::Acquire)
                && revision == self.view_revision
                && self.workspace.selection.matches(&selection) =>
            {
                let was_pending = self.view_job.take().is_some();
                let accepted_intent = self
                    .rebased_view
                    .take()
                    .filter(|(rebased_revision, _)| {
                        *rebased_revision == revision
                            && self.view_membership == self.membership_revision
                    })
                    .map_or(intent, |(_, rebased_intent)| rebased_intent);
                if navigation_is_current(&self.navigation, accepted_intent) {
                    self.install_view(selection, posts, replies);
                } else if was_pending && self.managed_runtime && !self.foreground_ready() {
                    // The UI can advance the shared intent just before this
                    // reply wins the worker's select. Hold the refresh until
                    // cancellation confirms we are keeping this selection.
                    self.deferred_view = Some(Box::new(Job::View {
                        epoch,
                        intent,
                        generation,
                        revision,
                        selection,
                        posts,
                        replies,
                    }));
                } else {
                    self.view_dirty = true;
                }
            }
            Job::Older(epoch, sequence, intent, selection, cursor, limit, result)
                if self.current(epoch) && self.history.sequence == sequence =>
            {
                self.history.job = None;
                if self.workspace.selection.matches(&selection)
                    && navigation_is_current(&self.navigation, intent)
                    && self
                        .workspace
                        .posts
                        .first()
                        .is_some_and(|post| post.id == cursor)
                    && let Some(room) = selection.room.as_deref()
                {
                    match result {
                        Ok(page) => {
                            let received = page.len();
                            let added = merge_older(&mut self.workspace.posts, page, room);
                            self.history.end = received < limit || added == 0;
                            self.history.requested =
                                self.workspace.posts.len().clamp(HISTORY_PAGE, HISTORY_MAX);
                        }
                        Err(error) if status(error) == Some(401) => self.expired(),
                        Err(error) if matches!(status(error), Some(403 | 404)) => {
                            // Revalidate the current room immediately; a
                            // public history response alone is not membership.
                            self.view_dirty = true;
                            self.directory_dirty = true;
                            self.history.error = true;
                        }
                        Err(_) => self.history.error = true,
                    }
                }
            }
            Job::Read(epoch, generation, result)
                if self.current_foreground_visit(epoch, generation) =>
            {
                self.receipt_job = None;
                self.receipt_drained = None;
                match result {
                    Ok(()) => self.invalidate_directory(),
                    Err(error) if status(error) == Some(401) => self.expired(),
                    Err(_) => self.mark_read = None,
                }
            }
            Job::Unread(epoch, generation, room, result)
                if self.current_foreground_visit(epoch, generation) =>
            {
                self.receipt_job = None;
                self.receipt_drained = None;
                match result {
                    Ok(()) => {
                        self.invalidate_directory();
                        if self.workspace.selection.room.as_ref() == Some(&room) {
                            self.status = "Marked unread for this visit".into();
                        }
                    }
                    Err(error) if status(error) == Some(401) => self.expired(),
                    Err(error) => {
                        self.error = format!("Could not confirm Mark as unread: {error}");
                        self.directory_dirty = true;
                    }
                }
            }
            Job::OriginalMembershipMissing {
                request,
                room,
                team,
                stamp,
            } if self.current(request.epoch) => {
                if self.current_original_request(&request) {
                    self.open_job = None;
                    self.intent = request.intent;
                    self.error = "This message is no longer available to this account.".into();
                }
                // Exact access evidence belongs to the session. A retired
                // visit cannot navigate, but it can report this room's loss.
                if self.denied.get(&room) != Some(&team) {
                    self.reject_room_membership_with_stamp(
                        &room,
                        &team,
                        Some(request.membership),
                        Some(&stamp),
                    );
                }
            }
            Job::Original(request, result) if self.current_original_request(&request) => {
                let intent = request.intent;
                self.open_job = None;
                if request.membership != self.membership_revision {
                    // An unrelated revocation can race the exact destination's
                    // membership read. Reissue the GETs once under the current
                    // scope. Never install the old body or its directory.
                    if !request.retried
                        && let Ok(read) = &result
                        && !self.denied.contains_key(&read.1.post.channel_id)
                        && self
                            .workspace
                            .teams
                            .iter()
                            .any(|team| team.id == read.0.selected)
                    {
                        self.read_original(OriginalRequest {
                            membership: self.membership_revision,
                            retried: true,
                            ..request
                        });
                        return;
                    }
                    self.intent = intent;
                    self.error = "Access changed while opening the message. Try again.".into();
                    return;
                }
                match result {
                    Ok(result) => {
                        self.intent = intent;
                        self.install_original(*result);
                    }
                    Err(error) if status(error) == Some(401) => self.expired(),
                    Err(error) => {
                        self.intent = intent;
                        self.error = if matches!(status(error), Some(403 | 404)) {
                            "This message is no longer available to this account.".into()
                        } else {
                            error.to_string()
                        };
                    }
                }
            }
            Job::Upload(epoch, id, name, result) if self.current(epoch) => {
                self.complete_upload(id, name, result);
            }
            Job::DraftFiles(check, result) if self.current(check.epoch) => {
                self.complete_attachment_check(check, result);
            }
            Job::Download(completion) => self.complete_download(completion),
            Job::Delivery(epoch, key, id, result, recovery) if self.current(epoch) => {
                self.complete_delivery(key, id, result, recovery);
            }
            _ => {}
        }
    }

    fn live_event(&mut self, event: Option<LiveEvent>) -> bool {
        match event {
            Some(LiveEvent::Connected) => {
                self.downloads.cancel_all();
                self.posting_access.invalidate();
                self.advance_membership_revision();
                self.post_revision = self.post_revision.wrapping_add(1);
                self.thread_revision = self.thread_revision.wrapping_add(1);
                self.live_online = true;
                self.connected = true;
                self.status = "Connected".into();
                self.favorites = None;
                self.cancel_favorites_read();
                self.sidebar_categories.invalidate();
                self.invalidate_directory();
                self.backfill_view();
                self.reconcile();
                true
            }
            Some(LiveEvent::Disconnected) | None => {
                if event.is_none() {
                    self.live = None;
                }
                self.connection_error();
                self.view_dirty = true;
                // The feed also emits Disconnected on failed handshake retries.
                // Leave REST polling alone until the live connection changes again.
                if std::mem::take(&mut self.live_online) {
                    self.reconnect_pending = self.managed_runtime && self.foreground;
                    if self.managed_runtime
                        && self.foreground_ready()
                        && self.writer.is_some()
                        && navigation_is_current(&self.navigation, self.intent)
                        && let Some(key) = self
                            .workspace
                            .selection
                            .destination(self.workspace.selection.root.is_some())
                        && self.draft_display.shows(self.epoch, &key)
                        && !self.denied.contains_key(&key.room)
                        && self.workspace.drafts.entries.contains_key(&key)
                    {
                        self.reconnect_editor =
                            Some((self.intent, self.workspace.selection.clone()));
                    }
                    self.downloads.cancel_all();
                    self.posting_access.invalidate();
                    self.advance_membership_revision();
                    self.backfill_view();
                }
                true
            }
            Some(LiveEvent::MembershipChanged(revoked_room)) => {
                self.sidebar_categories.invalidate();
                self.posting_access.invalidate();
                self.invalidate_directory();
                self.cancel_favorites_read();
                if let Some(room) = revoked_room {
                    self.revoke_room(&room);
                } else {
                    self.reconnect_editor = None;
                    self.advance_membership_revision();
                    self.stop_upload_when_access_changes();
                    self.downloads.cancel_all();
                    self.favorites = None;
                }
                self.view_dirty = true;
                true
            }
            Some(LiveEvent::PostChanged(room)) => {
                self.downloads.post_changed(room.as_deref());
                self.forward_source_changed(room.as_deref());
                self.mark_history_changed(room.as_deref());
                self.draft_post_changed(room.as_deref());
                self.post_revision = self.post_revision.wrapping_add(1);
                if room.is_none() || room == self.workspace.selection.room {
                    self.visible_post_revision = self.post_revision;
                }
                if self.workspace.selection.room.is_some()
                    && (room.is_none() || room == self.workspace.selection.room)
                {
                    self.invalidate_mutated_view();
                }
                true
            }
            Some(LiveEvent::FavoritesChanged(team)) => {
                if team
                    .as_ref()
                    .is_none_or(|id| id == &self.workspace.selection.team)
                {
                    self.refresh_favorites();
                    self.sidebar_categories.invalidate();
                    return true;
                }
                false
            }
            Some(LiveEvent::ChannelReadStateChanged) => {
                // A directory response queued before a read-state change can
                // still complete after cancellation, so also fence its ID.
                self.invalidate_directory();
                false
            }
            Some(LiveEvent::MembershipAdded { room, team }) => {
                self.recheck_rejoined_room(room, &team);
                self.directory_dirty = true;
                false
            }
            Some(LiveEvent::RoomsChanged) => {
                self.directory_dirty = true;
                false
            }
            Some(LiveEvent::ChannelChanged(ref id)) => {
                let forward_changed = self.forward_channel_changed(id);
                self.directory_dirty = true;
                self.mark_history_tail_changed(id);
                if self.workspace.selection.room.as_ref() == Some(id) {
                    self.posting_access.invalidate();
                    self.view_dirty = true;
                    self.receipt_needs_refresh = true;
                    *self.visibility.lock().unwrap() = None;
                    return true;
                }
                forward_changed
            }
            Some(LiveEvent::ThreadChanged(ref id)) => {
                self.thread_revision = self.thread_revision.wrapping_add(1);
                if self.workspace.selection.root.as_ref() == Some(id) {
                    self.view_dirty = true;
                }
                true
            }
            Some(LiveEvent::Notification(event)) => {
                if let Some(out) = &self.notification_events {
                    let _ = out.try_send((self.epoch, self.membership_revision, event));
                }
                false
            }
        }
    }

    fn connection_error(&mut self) {
        self.connected = false;
        self.status = "Reconnecting…".into();
    }

    fn backfill_view(&mut self) {
        // The old timeline can stay on screen while REST catches up. A result
        // already queued before this transition cannot authorize a read.
        self.view_generation.fetch_add(1, Ordering::AcqRel);
        self.view_ready = None;
        self.rebased_view = None;
        self.deferred_view = None;
        *self.visibility.lock().unwrap() = None;
        if let Some(job) = self.view_job.take() {
            job.abort();
        }
        self.view_dirty = true;
    }

    fn tick(&mut self) {
        if self.client.is_none() {
            return;
        }
        let now = Instant::now();
        if self.foreground {
            self.maybe_check_posting(now);
            self.observe_read_room();
            self.maybe_mark_unread();
            self.maybe_mark_read(now);
        }
        if self.directory_job.is_none() && (self.directory_dirty || now >= self.next_directory) {
            self.refresh_directory();
        }
        if self.view_job.is_none()
            && self.history.job.is_none()
            && navigation_is_current(&self.navigation, self.intent)
            && (self.view_dirty || self.deferred_view.is_some() || now >= self.next_view)
        {
            self.refresh_view();
        }
    }

    fn select_team(&mut self, id: String) {
        if self.workspace.selection.team == id
            || !self.workspace.teams.iter().any(|team| team.id == id)
        {
            return;
        }
        self.active_context = None;
        self.workspace.selection.team = id;
        self.workspace.rooms.clear();
        self.favorites = None;
        self.cancel_favorites_read();
        self.workspace.select_room(None);
        self.error.clear();
        self.read_error.clear();
        if let Some(job) = self.directory_job.take() {
            job.abort();
        }
        self.restart_view();
        self.refresh_directory();
    }

    fn invalidate_directory(&mut self) {
        self.directory_id = self.directory_id.wrapping_add(1);
        if let Some(job) = self.directory_job.take() {
            job.abort();
        }
        self.directory_dirty = true;
    }

    fn cancel_favorites_read(&mut self) {
        self.favorites_generation = self.favorites_generation.wrapping_add(1);
        if let Some(job) = self.favorites_job.take() {
            job.abort();
        }
    }

    fn refresh_favorites(&mut self) {
        if self.favorite_pending || self.workspace.selection.team.is_empty() {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        self.cancel_favorites_read();
        let epoch = self.epoch;
        let generation = self.favorites_generation;
        let team = self.workspace.selection.team.clone();
        self.favorites_job = Some(self.jobs.spawn(async move {
            let result = client.favorite_channels(&team).await;
            Job::Favorites(epoch, generation, team, result)
        }));
    }

    fn set_favorite(&mut self, team: String, room: String, favorite: bool) {
        if self.favorite_pending
            || self.categories_writing()
            || self.favorites.is_none()
            || self.workspace.selection.team != team
            || self.workspace.selection.room.as_deref() != Some(&room)
            || !self
                .workspace
                .rooms
                .iter()
                .any(|entry| entry.id == room && !entry.direct && entry.team_id == team)
        {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        self.cancel_favorites_read();
        self.favorite_pending = true;
        self.error.clear();
        let epoch = self.epoch;
        let membership = self.membership_revision;
        self.jobs.spawn(async move {
            let result = client.set_channel_favorite(&team, &room, favorite).await;
            Job::Favorite(epoch, membership, team, room, result)
        });
    }

    fn refresh_directory(&mut self) {
        let Some(client) = self.client.clone() else {
            return;
        };
        self.directory_id += 1;
        self.directory_dirty = false;
        self.next_directory = Instant::now() + DIRECTORY_REFRESH;
        let epoch = self.epoch;
        let id = self.directory_id;
        let chosen = self.workspace.selection.team.clone();
        let mut previous: HashSet<_> = self
            .workspace
            .teams
            .iter()
            .map(|team| team.id.clone())
            .collect();
        self.directory_job = Some(self.jobs.spawn(async move {
            let teams = match client.teams().await {
                Ok(teams) => teams,
                Err(error) => return Job::Directory(epoch, id, Err(error)),
            };
            let selected = teams
                .iter()
                .find(|team| team.id == chosen)
                .or_else(|| teams.first())
                .map(|team| team.id.clone())
                .unwrap_or_default();
            for team in &teams {
                previous.remove(&team.id);
            }
            if !previous.is_empty() || (!chosen.is_empty() && chosen != selected) {
                // Only the exceptional path needs an intermediate publication.
                // The UI may still display a different team behind a pending route.
                return Job::TeamsRemoved(epoch, id, teams, selected);
            }
            Self::directory_rooms(client, epoch, id, teams, selected).await
        }));
    }

    async fn directory_rooms(
        client: Client,
        epoch: u64,
        id: u64,
        teams: Vec<Team>,
        selected: String,
    ) -> Job {
        let rooms = if selected.is_empty() {
            Ok(Vec::new())
        } else {
            client.rooms(&selected).await
        };
        Job::Directory(
            epoch,
            id,
            rooms.map(|rooms| Directory {
                teams,
                selected,
                rooms,
            }),
        )
    }

    fn retire_missing_teams(&mut self, teams: Vec<Team>, selected: String) {
        self.downloads.cancel_missing_teams(&teams);
        self.directory_job = None;
        self.advance_membership_revision();
        self.workspace.teams = teams;
        self.cancel_upload_in_missing_team();
        if self.workspace.selection.team != selected {
            self.active_context = None;
            self.favorites = None;
            self.cancel_favorites_read();
            self.workspace.selection.team = selected.clone();
            for room in self.workspace.rooms.drain(..) {
                self.workspace.known_rooms.remove(&room.id);
            }
            self.workspace.select_room(None);
            self.read_error = "This conversation is no longer available.".into();
            self.restart_view();
        }
        if selected.is_empty() {
            return;
        }
        if let Some(client) = self.client.clone() {
            // Keep the same request guard. A team selection, invalidation or
            // sign-out must also retire this second phase.
            self.directory_job = Some(self.jobs.spawn(Self::directory_rooms(
                client,
                self.epoch,
                self.directory_id,
                self.workspace.teams.clone(),
                selected,
            )));
        }
    }

    fn install_directory(&mut self, directory: Directory) {
        self.downloads.cancel_missing_teams(&directory.teams);
        // A shared DM can be present in both directories even when access
        // to the previous team has been lost.
        let mut membership_changed = !self.workspace.selection.team.is_empty()
            && self.workspace.selection.team != directory.selected
            && !directory
                .teams
                .iter()
                .any(|team| team.id == self.workspace.selection.team);
        self.workspace.teams = directory.teams;
        let team = directory.selected;
        if self.workspace.selection.team != team {
            self.favorites = None;
            self.active_context = None;
            self.workspace.selection.team = team.clone();
            self.workspace.select_room(None);
        }
        self.apply_directory_membership(&team, &directory.rooms);
        let rooms: Vec<_> = directory
            .rooms
            .into_iter()
            .filter(|room| !self.denied.contains_key(&room.id))
            .collect();
        self.cancel_upload_not_in_directory(&team, &rooms);
        self.downloads.cancel_missing_rooms(&team, &rooms);
        for id in removed_room_ids(&self.workspace.rooms, &rooms, |room| &room.id) {
            self.workspace.known_rooms.remove(id);
            membership_changed = true;
        }
        if membership_changed {
            self.advance_membership_revision();
        }
        let target = self.sidebar_target.take().filter(|target| {
            target.intent == self.intent && navigation_is_current(&self.navigation, target.intent)
        });
        if let Some(mut target) = target {
            // Do not allow a periodic refresh to implicitly open (and later
            // mark as read) the first remaining room after a failed click.
            self.workspace.replace_rooms(rooms);
            if let Some(id) = target.room.take() {
                let allowed =
                    team == target.team && self.workspace.rooms.iter().any(|room| room.id == id);
                self.workspace.select_room(allowed.then_some(id));
                if !allowed {
                    self.error = "This conversation is no longer available.".into();
                    self.sidebar_target = Some(target);
                }
                self.active_context = None;
                self.restart_view();
            } else {
                self.sidebar_target = Some(target);
            }
        } else if self.workspace.install_rooms(rooms) || self.workspace.selection.room.is_none() {
            self.active_context = None;
            self.restart_view();
        }
        self.refresh_favorites();
        self.read_error.clear();
        if !self.connected {
            self.status = "Online · checking for updates".into();
        }
    }

    fn select_room(&mut self, id: String) {
        if (self.workspace.selection.room.as_ref() == Some(&id) && self.active_context.is_none())
            || !self.workspace.rooms.iter().any(|room| room.id == id)
        {
            return;
        }
        self.error.clear();
        self.read_error.clear();
        self.active_context = None;
        self.workspace.select_room(Some(id));
        self.restart_view();
    }

    fn open_thread(&mut self, room: &str, id: String) {
        if self.workspace.selection.room.as_deref() != Some(room) {
            return;
        }
        let Some(post) = self.workspace.posts.iter().find(|post| post.id == id) else {
            self.error = "This thread is no longer available.".into();
            return;
        };
        let root = if post.root_id.is_empty() {
            id
        } else {
            post.root_id.clone()
        };
        if self.workspace.selection.root.as_ref() != Some(&root) {
            self.error.clear();
            self.workspace.select_thread(Some(root));
            self.restart_view();
        }
    }

    fn restart_view(&mut self) {
        self.history.cancel();
        if self.history.room != self.workspace.selection.room {
            self.history.reset(self.workspace.selection.room.clone());
        }
        if let Some(job) = self.view_job.take() {
            job.abort();
        }
        // A read already sent may still commit after aborting its local
        // future. Keep its task in the shared mutation lane until it resolves.
        self.observe_read_room();
        self.view_ready = None;
        self.root_post = None;
        self.ensure_editors();
        if let Some(writer) = &self.writer {
            writer.flush();
        }
        self.refresh_view();
    }

    fn can_load_history(&self) -> bool {
        self.active_context.is_none()
            && self.history.room == self.workspace.selection.room
            && self.view_ready.as_ref() == Some(&self.workspace.selection)
            && self.workspace.posts.len() >= HISTORY_PAGE
            && self.workspace.posts.len() < HISTORY_MAX
            && !self.history.end
    }

    fn load_older(&mut self) {
        if !self.can_load_history() || self.history.job.is_some() {
            return;
        }
        let (Some(client), Some(room), Some(first)) = (
            self.client.clone(),
            self.workspace.selection.room.clone(),
            self.workspace.posts.first(),
        ) else {
            return;
        };
        let selection = self.workspace.selection.clone();
        let epoch = self.epoch;
        let intent = self.intent;
        let cursor = first.id.clone();
        let limit = HISTORY_PAGE.min(HISTORY_MAX - self.workspace.posts.len());
        if let Some(job) = self.view_job.take() {
            job.abort();
        }
        self.history.error = false;
        self.history.sequence = self.history.sequence.wrapping_add(1);
        let sequence = self.history.sequence;
        self.history.job = Some(self.jobs.spawn(async move {
            let result = client.older_posts(&room, &cursor, limit).await;
            Job::Older(epoch, sequence, intent, selection, cursor, limit, result)
        }));
    }

    fn refresh_view(&mut self) {
        if !self.foreground || self.awaiting_foreground_directory || self.history.job.is_some() {
            return;
        }
        self.view_dirty = false;
        self.next_view = Instant::now()
            + if self.connected {
                ONLINE_REFRESH
            } else {
                OFFLINE_REFRESH
            };
        let (Some(client), Some(room)) =
            (self.client.clone(), self.workspace.selection.room.clone())
        else {
            return;
        };
        let selection = self.workspace.selection.clone();
        let context = self.active_context.clone();
        // Leave headroom when the server already returned the beginning:
        // new posts should not drop its oldest item while below the cap.
        let window = if self.history.end && self.history.requested > HISTORY_PAGE {
            (self.history.requested + HISTORY_PAGE).min(HISTORY_MAX)
        } else {
            self.history.requested
        };
        let intent = self.intent;
        let epoch = self.epoch;
        let require_membership = self.managed_runtime
            && (self.reconnect_pending
                || selection.root.is_some()
                || (context.is_none() && window <= HISTORY_PAGE));
        let generation = self.view_generation.load(Ordering::Acquire);
        self.view_revision = self.view_revision.wrapping_add(1);
        self.view_membership = self.membership_revision;
        self.rebased_view = None;
        self.deferred_view = None;
        let revision = self.view_revision;
        self.view_job = Some(self.jobs.spawn(async move {
            let (mut posts, replies) = tokio::join!(
                async {
                    match context {
                        Some(id) => client.refresh_anchored_timeline(&room, &id).await,
                        None if window > HISTORY_PAGE => client
                            .history_window(&room, window)
                            .await
                            .map(|posts| (posts, false)),
                        None => client.posts(&room).await.map(|posts| (posts, false)),
                    }
                },
                async {
                    match &selection.root {
                        Some(root) => Some(client.thread(root).await),
                        None => None,
                    }
                }
            );
            if require_membership
                && posts.is_ok()
                && let Err(error) = client.require_membership(&room).await
            {
                posts = Err(error);
            }
            Job::View {
                epoch,
                intent,
                generation,
                revision,
                selection,
                posts,
                replies,
            }
        }));
    }

    fn install_view(
        &mut self,
        selection: Selection,
        posts: Result<(Vec<Post>, bool)>,
        replies: Option<Result<Vec<Post>>>,
    ) {
        let Some(room) = selection.room.as_deref() else {
            return;
        };
        if self.reconnect_pending {
            let reply_status = replies.as_ref().and_then(|result| match result {
                Err(error) => status(*error),
                Ok(_) => None,
            });
            if reply_status == Some(401) {
                self.expired();
                return;
            }
            if selection.root.is_some()
                && matches!(reply_status, Some(403 | 404))
                && self.view_membership == self.membership_revision
                && !matches!(&posts, Err(error) if matches!(status(*error), Some(401 | 403 | 404)))
            {
                self.retire_reconnect_thread();
                return;
            }
        }
        let (posts, anchor_gone) = match posts {
            Ok(posts) => posts,
            Err(error) => {
                match status(error) {
                    Some(401) => self.expired(),
                    Some(403 | 404) => {
                        self.revoke_room(room);
                        self.directory_dirty = true;
                    }
                    _ => {
                        self.read_error = error.to_string();
                        self.connection_error();
                    }
                }
                return;
            }
        };
        if self.reconnect_pending {
            if self.view_membership != self.membership_revision {
                self.view_dirty = true;
                return;
            }
            if let Some(root) = &selection.root {
                match &replies {
                    Some(Ok(rows))
                        if rows.iter().any(|post| {
                            post.id == *root && post.channel_id == room && post.root_id.is_empty()
                        }) => {}
                    Some(Err(error)) if !matches!(status(*error), Some(403 | 404)) => {
                        self.read_error = error.to_string();
                        return;
                    }
                    _ => {
                        self.retire_reconnect_thread();
                        return;
                    }
                }
            }
            self.reconnect_pending = false;
            self.reconnect_editor = None;
        }
        self.downloads.observe_posts(room, &posts);

        if anchor_gone {
            self.active_context = None;
        }
        if self.history.end && self.history.requested > HISTORY_PAGE {
            if posts.len() >= HISTORY_MAX
                && self.workspace.posts.first().zip(posts.first()).is_some_and(
                    |(previous, updated)| {
                        (updated.created_at, &updated.id) > (previous.created_at, &previous.id)
                    },
                )
            {
                self.history.end = false;
            }
            self.history.requested = posts.len().clamp(HISTORY_PAGE, HISTORY_MAX);
        }
        self.view_ready = Some(selection.clone());
        // If another event landed during the refresh, wait for its follow-up
        // before allowing the unbounded channel-view request.
        self.receipt_needs_refresh &= self.view_dirty;
        self.workspace.posts = posts
            .into_iter()
            .filter(|post| post.channel_id == room)
            .collect();
        self.read_error.clear();
        if !self.connected {
            self.status = "Online · checking for updates".into();
        }
        match replies {
            Some(Ok(replies)) => {
                self.downloads.observe_posts(room, &replies);
                self.root_post = replies
                    .iter()
                    .find(|post| {
                        post.channel_id == room && selection.root.as_ref() == Some(&post.id)
                    })
                    .cloned();
                if self.root_post.is_none()
                    && let Some(root) = &selection.root
                {
                    self.cancel_thread_upload(room, root);
                }
                self.workspace.replies = replies
                    .into_iter()
                    .filter(|post| {
                        post.channel_id == room && selection.root.as_ref() == Some(&post.root_id)
                    })
                    .collect();
            }
            Some(Err(error)) => match status(error) {
                Some(401) => {
                    self.expired();
                    return;
                }
                Some(403 | 404) => {
                    if let Some(root) = &selection.root {
                        self.cancel_thread_upload(room, root);
                    }
                    self.workspace.select_thread(None);
                    self.root_post = None;
                    self.read_error = "This thread is no longer available.".into();
                }
                _ => self.read_error = error.to_string(),
            },
            None => {}
        }
        self.remember_open_drafts();
    }

    fn retire_reconnect_thread(&mut self) {
        self.reconnect_editor = None;
        self.workspace.select_thread(None);
        self.restart_view();
        self.read_error = "This thread is no longer available.".into();
    }

    fn allow_room(&mut self, room: &str) {
        self.channels.membership_rechecks.remove(room);
        if self.denied.contains_key(room) {
            Arc::make_mut(&mut self.denied).remove(room);
        }
    }

    fn revoke_room(&mut self, room: &str) {
        self.revoke_room_with_team(room, None);
    }

    fn revoke_room_with_team(&mut self, room: &str, confirmed_team: Option<&str>) {
        if self
            .reconnect_editor
            .as_ref()
            .is_some_and(|(_, source)| source.room.as_deref() == Some(room))
        {
            self.reconnect_editor = None;
        }
        // Both the live event and a denied history fetch retire old results.
        if self
            .foreground_navigation
            .as_ref()
            .and_then(|pending| pending.original_source_room.as_deref())
            == Some(room)
        {
            self.foreground_navigation = None;
        }
        self.advance_membership_revision();
        self.downloads.revoke_room(room);
        self.channels.membership_rechecks.remove(room);
        let selected = self.workspace.selection.room.as_deref() == Some(room);
        let known = self.workspace.known_rooms.remove(room);
        if let Some(team) = confirmed_team {
            Arc::make_mut(&mut self.denied).insert(room.into(), team.into());
        } else if known || selected {
            // A known room may be offscreen in a different team. The current
            // selection cannot supply its team, and an existing proof wins.
            let rooms = &self.workspace.rooms;
            Arc::make_mut(&mut self.denied)
                .entry(room.into())
                .or_insert_with(|| {
                    rooms
                        .iter()
                        .find(|candidate| candidate.id == room)
                        .map(|candidate| candidate.team_id.clone())
                        .unwrap_or_default()
                });
        }
        if let Some(ids) = &mut self.favorites {
            ids.retain(|id| id != room);
        }
        self.workspace
            .rooms
            .retain(|candidate| candidate.id != room);
        if self.upload_room() == Some(room) {
            self.stop_room_upload();
        }
        self.attachments.retain(|key, _| key.room != room);
        self.restored_files.retain(|key, _| key.room != room);
        if selected {
            self.active_context = None;
            self.workspace
                .select_room(self.workspace.rooms.first().map(|entry| entry.id.clone()));
            self.read_error = "This conversation is no longer available.".into();
            self.restart_view();
        }
    }

    fn apply_post_change(&mut self, change: crate::post_actions::ConfirmedChange) {
        self.downloads.apply_post_change(&change);
        self.mark_history_changed(Some(&change.room));
        self.cancel_deleted_thread_upload(&change);
        if self.workspace.selection.room.as_deref() != Some(&change.room) {
            return;
        }
        change.apply_to(&mut self.workspace.posts);
        change.apply_to(&mut self.workspace.replies);
        if let Some(parent) = &mut self.root_post {
            change.update(parent);
        }
        if self
            .workspace
            .selection
            .root
            .as_deref()
            .is_some_and(|root| change.removes(root))
        {
            self.workspace.select_thread(None);
            self.root_post = None;
        }
        if self
            .active_context
            .as_deref()
            .is_some_and(|anchor| change.removes(anchor))
        {
            self.active_context = None;
        }
        self.invalidate_mutated_view();
    }

    fn invalidate_mutated_view(&mut self) {
        // An aborted read may already have queued a snapshot from before the mutation.
        self.view_revision = self.view_revision.wrapping_add(1);
        self.history.cancel();
        if let Some(job) = self.view_job.take() {
            job.abort();
        }
        self.view_dirty = true;
        self.tick();
    }

    fn request_unread(&mut self, room: String, post: String) {
        if !self.foreground
            || self.workspace.selection.room.as_ref() != Some(&room)
            || !self
                .workspace
                .posts
                .iter()
                .any(|row| row.id == post && row.channel_id == room && row.root_id.is_empty())
        {
            return;
        }
        if !self.read_order.request_unread(room, post) {
            self.error = "An unread update is already queued. Try again in a moment.".into();
            return;
        }
        self.error.clear();
        // The successful read cache must not prevent a later deliberate
        // return from clearing this new unread marker.
        self.mark_read = None;
        self.maybe_mark_unread();
    }

    fn maybe_mark_unread(&mut self) {
        if !self.foreground {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        let Some((room, post)) = self.read_order.next_unread(self.receipt_job.is_some()) else {
            return;
        };
        let epoch = self.epoch;
        let generation = self.receipt_generation;
        let (finished, drained) = tokio::sync::oneshot::channel::<()>();
        self.receipt_drained = Some(drained);
        self.receipt_job = Some(self.jobs.spawn(async move {
            let _finished = finished;
            Job::Unread(
                epoch,
                generation,
                room,
                client.mark_channel_unread_from(&post).await,
            )
        }));
    }

    fn observe_read_room(&mut self) {
        let room = self.workspace.selection.room.as_deref();
        self.read_order.observe_room(room);
        // Another client can mark the same post unread between visits.
        if self
            .mark_read
            .as_ref()
            .is_some_and(|(marked_room, _)| Some(marked_room.as_str()) != room)
        {
            self.mark_read = None;
        }
    }

    fn maybe_mark_read(&mut self, now: Instant) {
        let selection = &self.workspace.selection;
        let Some(room) = selection.room.clone() else {
            return;
        };
        if !self.foreground
            || self.active_context.is_some()
            || self.receipt_needs_refresh
            || !navigation_is_current(&self.navigation, self.intent)
            || self.receipt_job.is_some()
            || self.read_order.blocks_auto_read(&room)
            || self.view_ready.as_ref() != Some(selection)
        {
            return;
        }
        let Some(latest) = self.workspace.posts.last().map(|post| post.id.clone()) else {
            return;
        };
        let mark = (room.clone(), latest.clone());
        if self.mark_read.as_ref() == Some(&mark) || !self.is_readable(selection, &latest, now) {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        let selection = selection.clone();
        let epoch = self.epoch;
        let visibility = self.visibility.clone();
        let navigation = self.navigation.clone();
        let view_generation = self.view_generation.clone();
        let generation = view_generation.load(Ordering::Acquire);
        let intent = self.intent;
        let receipt_generation = self.receipt_generation;
        let (finished, drained) = tokio::sync::oneshot::channel::<()>();
        self.mark_read = Some(mark);
        self.receipt_drained = Some(drained);
        self.receipt_job = Some(self.jobs.spawn(async move {
            let _finished = finished;
            let ready =
                visibility.lock().unwrap().as_ref().is_some_and(|view| {
                    view.ready(epoch, intent, &selection, &latest, Instant::now())
                }) && navigation_is_current(&navigation, intent)
                    && generation == view_generation.load(Ordering::Acquire);
            let result = if ready {
                client.mark_read(&room).await
            } else {
                Err(Error::InvalidInput(
                    "The conversation is no longer visible.",
                ))
            };
            Job::Read(epoch, receipt_generation, result)
        }));
    }

    fn current_foreground_visit(&self, epoch: u64, generation: u64) -> bool {
        self.foreground && self.current(epoch) && self.receipt_generation == generation
    }

    fn is_readable(&self, selection: &Selection, latest: &str, now: Instant) -> bool {
        self.visibility
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|view| view.ready(self.epoch, self.intent, selection, latest, now))
    }

    fn current_original_request(&self, request: &OriginalRequest) -> bool {
        self.current_foreground_visit(request.epoch, request.foreground_generation)
            && self.navigation.load(Ordering::Acquire) == request.intent
    }

    fn open_original(&mut self, intent: u64, id: String, thread: bool) {
        self.read_original(OriginalRequest {
            epoch: self.epoch,
            foreground_generation: self.receipt_generation,
            membership: self.membership_revision,
            intent,
            id,
            include_thread: thread,
            retried: false,
        });
    }

    fn read_original(&mut self, request: OriginalRequest) {
        if !self.current_original_request(&request) {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        if let Some(job) = self.open_job.take() {
            job.abort();
        }
        self.history_read = None;
        let current_team = self.workspace.selection.team.clone();
        let add_stamp = self.membership_add_stamp_for_unknown_room();
        self.open_job = Some(self.jobs.spawn(async move {
            let mut missing = None;
            let result = async {
                let original = client
                    .open_original_observing_membership(
                        &request.id,
                        request.include_thread,
                        |room, team| missing = Some((room.to_owned(), team.to_owned())),
                    )
                    .await?;
                let teams = client.teams().await?;
                let team = if original.team_id.is_empty() {
                    current_team
                } else {
                    original.team_id.clone()
                };
                let selected = teams
                    .iter()
                    .find(|candidate| candidate.id == team)
                    .or_else(|| teams.first())
                    .map(|candidate| candidate.id.clone())
                    .ok_or(Error::InvalidInput(
                        "Join a workspace team to open this conversation.",
                    ))?;
                let rooms = client.rooms(&selected).await?;
                if !rooms.iter().any(|room| room.id == original.post.channel_id) {
                    return Err(Error::InvalidInput(
                        "This conversation is no longer available.",
                    ));
                }
                Ok(Box::new((
                    Directory {
                        teams,
                        selected,
                        rooms,
                    },
                    original,
                )))
            }
            .await;
            match missing {
                Some((room, team)) => Job::OriginalMembershipMissing {
                    request,
                    room,
                    team,
                    stamp: add_stamp,
                },
                None => Job::Original(request, result),
            }
        }));
    }

    // Both the draft and original-message routes verify the exact target
    // separately. Their directory response cannot clear a different room's
    // denial, even after a pending membership probe has completed.
    fn install_route_rooms(&mut self, mut rooms: Vec<Room>, target: &str) {
        self.allow_room(target);
        if !self.denied.is_empty() {
            rooms.retain(|room| !self.denied.contains_key(&room.id));
        }
        self.downloads.cancel_missing_teams(&self.workspace.teams);
        self.downloads
            .cancel_missing_rooms(&self.workspace.selection.team, &rooms);
        self.workspace.install_rooms(rooms);
    }

    fn install_original(&mut self, (directory, original): (Directory, OpenOriginal)) {
        if let Some(job) = self.directory_job.take() {
            job.abort();
        }
        if let Some(job) = self.view_job.take() {
            job.abort();
        }
        self.directory_id += 1;
        self.view_ready = None;
        self.root_post = None;
        if self.workspace.selection.team != directory.selected {
            self.favorites = None;
            self.cancel_favorites_read();
        }
        self.workspace.selection.team = directory.selected;
        self.workspace.teams = directory.teams;
        let room = original.post.channel_id;
        self.install_route_rooms(directory.rooms, &room);
        self.refresh_favorites();
        self.workspace.select_room(Some(room.clone()));
        self.history.reset(Some(room.clone()));
        self.observe_read_room();
        self.workspace.posts = original
            .timeline
            .into_iter()
            .filter(|post| post.channel_id == room)
            .collect();
        if !original.post.root_id.is_empty() || !original.thread.is_empty() {
            let root = if original.post.root_id.is_empty() {
                original.post.id.clone()
            } else {
                original.post.root_id
            };
            self.workspace.select_thread(Some(root.clone()));
            self.root_post = original
                .thread
                .iter()
                .find(|post| post.channel_id == room && post.id == root)
                .cloned();
            self.workspace.replies = original
                .thread
                .into_iter()
                .filter(|post| post.channel_id == room && post.root_id == root)
                .collect();
        }
        self.active_context = Some(original.post.id);
        self.view_ready = Some(self.workspace.selection.clone());
        self.next_view = Instant::now() + ONLINE_REFRESH;
        self.next_directory = Instant::now() + DIRECTORY_REFRESH;
        self.error.clear();
        self.read_error.clear();
        self.ensure_editors();
        if let Some(writer) = &self.writer {
            writer.flush();
        }
    }

    fn ensure_editors(&mut self) {
        for reply in [false, true] {
            if let Some(key) = self.workspace.selection.destination(reply) {
                self.ensure_draft(&key);
            }
        }
        self.restore_visible_attachments();
    }

    fn ensure_draft(&mut self, key: &Destination) {
        self.load_draft_attachments(key);
        if self.workspace.drafts.entries.contains_key(key)
            && (!self.unreadable_drafts.contains(key) || self.unwritten_edits.contains_key(key))
        {
            return;
        }
        let text = match self
            .store
            .as_ref()
            .map(|store| store.try_draft(&key.room, key.root.as_deref()))
        {
            Some(Ok(text)) => text,
            Some(Err(_)) => {
                self.storage_error = "Couldn’t read this draft from disk.".into();
                // The editor is still usable. Its blank placeholder is not
                // proof that the file is empty or that it can be overwritten.
                self.unreadable_drafts.insert(key.clone());
                self.workspace
                    .drafts
                    .entries
                    .entry(key.clone())
                    .or_default();
                return;
            }
            None => String::new(),
        };
        self.unreadable_drafts.remove(key);
        self.workspace
            .drafts
            .entries
            .insert(key.clone(), Draft { text, edit: 0 });
    }

    fn edit(&mut self, key: &Destination, draft: Draft) {
        if !self.workspace.known_rooms.contains(&key.room) || self.denied.contains_key(&key.room) {
            // A keystroke from the last visible frame can be queued behind
            // a revocation. Keep only a newer revision of an editor already
            // loaded for this account. Do not load attachments or allow the
            // destination to become visible, sendable or otherwise active.
            if self
                .workspace
                .drafts
                .entries
                .get(key)
                .is_some_and(|old| draft.edit > old.edit)
            {
                self.edit_local_draft(key, draft);
            }
            return;
        }
        if !self.unreadable_drafts.contains(key) {
            self.ensure_draft(key);
        }
        self.edit_local_draft(key, draft);
    }

    fn edit_local_draft(&mut self, key: &Destination, draft: Draft) {
        if self.writer.is_none()
            && let Some(old) = self.workspace.drafts.entries.get(key)
            && draft.edit >= old.edit
            && draft.text != old.text
        {
            self.unwritten_edits
                .entry(key.clone())
                .or_insert_with(|| old.text.clone());
        }
        if self.workspace.drafts.edit(key, draft) {
            self.persist_draft(key);
        }
    }

    fn persist_draft(&mut self, key: &Destination) {
        let Some(draft) = self.workspace.drafts.entries.get(key) else {
            return;
        };
        if self.unreadable_drafts.contains(key) {
            if draft.text.is_empty() {
                self.unwritten_edits.remove(key);
            } else {
                self.unwritten_edits.entry(key.clone()).or_default();
            }
            self.storage_error =
                "Couldn’t save this draft to disk. The text is still in the editor.".into();
            return;
        }
        if self
            .writer
            .as_ref()
            .is_some_and(|writer| writer.edit(key.clone(), draft.clone()))
        {
            self.unwritten_edits.remove(key);
        } else {
            if draft.text.is_empty() && self.store.is_none() {
                self.unwritten_edits.remove(key);
            } else {
                self.unwritten_edits.entry(key.clone()).or_default();
            }
            self.storage_error =
                "Couldn’t save this draft to disk. The text is still in the editor.".into();
            self.storage_failed = true;
        }
    }

    // This command follows all editor changes on the same queue. A failed
    // fence retains the batch so the user can fix the disk and try again.
    fn drafts_ready_for_exit(&mut self) -> bool {
        self.drafts_ready_for_exit_with(DraftWriter::fence)
    }

    fn drafts_ready_for_exit_with(&mut self, fence: impl FnOnce(&DraftWriter) -> bool) -> bool {
        if !self.save_expired_drafts() {
            return false;
        }
        if !self.retained_draft_inputs.is_empty() {
            return false;
        }
        if self.writer.as_ref().is_some_and(|writer| !fence(writer)) {
            return false;
        }
        if self.unwritten_edits.is_empty() {
            return true;
        }
        // Startup can fail before a writer exists. Only an authenticated
        // session may reopen storage. Retain any existing generation fence.
        if self.store.is_none()
            && let Some(binding) = self.session.as_ref()
        {
            self.store = open_sessions()
                .and_then(|sessions| sessions.open_local_state(binding))
                .ok()
                .flatten();
        }
        let Some(store) = self.store.as_mut() else {
            return false;
        };
        self.unwritten_edits.retain(|key, original| {
            let Some(current) = self.workspace.drafts.entries.get(key) else {
                return true;
            };
            let saved = store
                .try_recover_draft(&key.room, key.root.as_deref(), original, &current.text)
                .unwrap_or(false);
            if saved {
                self.unreadable_drafts.remove(key);
            }
            !saved
        });
        self.unwritten_edits.is_empty()
    }

    fn save_expired_drafts(&mut self) -> bool {
        if let Some(writes) = self.expired_draft_writes.as_mut() {
            if !writes.receive_display() {
                return false;
            }
            let (mut edits, erased) = match writes.save() {
                DraftFence::Saved => (HashMap::new(), false),
                DraftFence::Retry => return false,
                DraftFence::AccountErased(edits) => (edits, true),
            };
            // Final renderer edits remain available for checked recovery in memory.
            for (key, draft) in &writes.late {
                if edits
                    .get(key)
                    .is_none_or(|accepted| draft.edit > accepted.edit)
                {
                    edits.insert(key.clone(), draft.clone());
                }
            }
            if !edits.is_empty() {
                let Some(binding) = writes.binding.take() else {
                    return false;
                };
                self.retained_draft_inputs.push(RetainedDraftInput {
                    restore_receipts: HashMap::new(),
                    binding,
                    continuity: writes.continuity.take(),
                    epoch: writes.epoch,
                    edits,
                });
            }
            if erased && let Some(writer) = writes.writer.take() {
                if self.managed_runtime {
                    // This fence was terminal and no further edits can enter the writer.
                    writer.finish(crate::draft_io::ExitMode::DiscardUnwritten);
                } else {
                    writer.discard_without_waiting();
                }
            }
        }
        self.expired_draft_writes = None;
        true
    }

    fn ready_for_authentication(&mut self) -> bool {
        if !self.save_expired_drafts() {
            self.error = "Couldn’t save a draft from the expired session. Retry after local storage is available.".into();
            return false;
        }
        if let Some(binding) = self.uncertain_commit.as_ref() {
            match open_sessions().and_then(|sessions| sessions.resolve(binding)) {
                Ok(_) => self.uncertain_commit = None,
                Err(_) => {
                    self.error = "Couldn’t determine whether the previous sign-in was saved. Retry when local storage is available.".into();
                    return false;
                }
            }
        }
        self.retry_session_removal();
        self.retirement.is_none()
    }

    fn fence_drafts(&mut self) -> bool {
        if self.storage_failed || !self.writer.as_ref().is_some_and(DraftWriter::fence) {
            self.error = "Draft storage is unavailable. Your message stays in the editor.".into();
            false
        } else {
            true
        }
    }

    fn restore_attempts(&mut self) {
        let Some(store) = self.store.as_ref() else {
            return;
        };
        match store.pending_sends_for_recovery() {
            Ok((sends, skipped_invalid_records)) => {
                if skipped_invalid_records {
                    if !self.storage_error.is_empty() {
                        self.storage_error.push('\n');
                    }
                    self.storage_error
                        .push_str("A local draft or send record couldn’t be read.");
                }
                for send in sends {
                    let key = Destination {
                        room: send.channel_id,
                        root: send.root_id,
                    };
                    self.workspace.drafts.attempts.insert(
                        key,
                        Attempt {
                            id: send.pending_id,
                            draft: Draft {
                                text: send.body,
                                edit: 0,
                            },
                            checking: false,
                        },
                    );
                }
            }
            Err(_) => {
                self.storage_error =
                    "Couldn’t read pending sends. New messages require working draft storage."
                        .into();
                self.storage_failed = true;
            }
        }
    }

    fn send(&mut self, key: Destination, draft: Draft, file_ids: Vec<String>) {
        if !self.can_use_draft_attachments(&key)
            || self.uploads.contains(&key)
            || self.attachment_checks.contains(&key)
        {
            return;
        }
        // An acknowledgement clears the text but keeps its edit number. A
        // queued submit from the previous frame must neither resurrect that
        // text nor submit a newer edit on the user's behalf.
        if let Some(current) = self.workspace.drafts.entries.get(&key)
            && (draft.edit < current.edit
                || (draft.edit == current.edit && draft.text != current.text))
        {
            return;
        }
        self.edit(&key, draft);
        // Attachment changes can preserve the text and its edit number even
        // after delivery. A queued submit only authorizes the files it saw.
        if file_ids != self.attachment_ids(&key) {
            return;
        }
        if self.workspace.drafts.attempts.contains_key(&key) {
            self.recover(key);
            return;
        }
        if self.posting_restriction(&key).is_some() {
            return;
        }
        let Some(draft) = self.workspace.drafts.entries.get(&key).cloned() else {
            return;
        };
        if draft.text.trim().is_empty() && file_ids.is_empty() {
            return;
        }
        if self.restored_files.contains_key(&key) && !file_ids.is_empty() {
            self.check_draft_attachments(key, Some(draft));
            return;
        }
        self.dispatch_send(key, draft, file_ids);
    }

    fn dispatch_send(&mut self, key: Destination, draft: Draft, file_ids: Vec<String>) {
        if self.unreadable_drafts.contains(&key) {
            self.error = "Draft storage is unavailable. Your message stays in the editor.".into();
            return;
        }
        if self.posting_restriction(&key).is_some() {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        self.error.clear();
        self.delivery_errors.remove(&key);
        if !self.fence_drafts() {
            return;
        }
        let Some(store) = self.store.as_mut() else {
            self.error = "Can’t send until this account’s draft storage is available.".into();
            return;
        };
        let id = Uuid::new_v4().simple().to_string();
        let record = PendingSend {
            pending_id: id.clone(),
            channel_id: key.room.clone(),
            root_id: key.root.clone(),
            body: draft.text.clone(),
            file_ids: file_ids.clone(),
        };
        if store
            .set_draft(&key.room, key.root.as_deref(), &draft.text)
            .is_err()
            || store.record_draft_send(&record).is_err()
        {
            self.error =
                "Couldn’t save the send attempt. The message was kept in the editor.".into();
            return;
        }
        self.workspace.drafts.attempts.insert(
            key.clone(),
            Attempt {
                id: id.clone(),
                draft: draft.clone(),
                checking: true,
            },
        );
        let epoch = self.epoch;
        self.jobs.spawn(async move {
            let result = client
                .send_with_files(&key.room, key.root.as_deref(), &draft.text, &id, &file_ids)
                .await
                .map(Some);
            Job::Delivery(epoch, key, id, result, false)
        });
    }

    fn complete_delivery(
        &mut self,
        key: Destination,
        id: String,
        result: Result<Option<Post>>,
        recovery: bool,
    ) {
        if !self
            .workspace
            .drafts
            .attempts
            .get(&key)
            .is_some_and(|attempt| attempt.id == id)
        {
            return;
        }
        match result {
            Ok(Some(post))
                if post.channel_id == key.room
                    && key.root.as_deref().unwrap_or_default() == post.root_id
                    && post.pending_id == id =>
            {
                if !self.fence_drafts() {
                    if let Some(attempt) = self.workspace.drafts.attempts.get_mut(&key) {
                        attempt.checking = false;
                    }
                    return;
                }
                let (Some(client), Some(store)) = (&self.client, self.store.as_mut()) else {
                    return;
                };
                let proof = ConfirmedSend {
                    server: client.server(),
                    user_id: &post.user_id,
                    channel_id: &post.channel_id,
                    root_id: (!post.root_id.is_empty()).then_some(post.root_id.as_str()),
                    pending_id: &post.pending_id,
                };
                match store.confirm_send(proof) {
                    Ok(Some(completed)) => {
                        if self.can_remember_emoji_in(&key.room) {
                            let glyphs = self
                                .workspace
                                .drafts
                                .attempts
                                .get(&key)
                                .map(|attempt| {
                                    crate::composer::emoji_history::delivered(&attempt.draft.text)
                                })
                                .unwrap_or_default();
                            self.remember_emoji(&glyphs);
                        }
                        if completed.draft_cleared {
                            let cleared = self.workspace.drafts.acknowledge(&key, &id);
                            if !cleared {
                                // A newer editor revision can exist even when the disk write failed.
                                self.persist_draft(&key);
                            }
                        } else {
                            self.workspace.drafts.attempts.remove(&key);
                        }
                        if let Some(files) = self.attachments.get_mut(&key) {
                            files.retain(|file| !completed.file_ids.contains(&file.id));
                        }
                        if self.workspace.selection.room.as_ref() == Some(&key.room) {
                            self.view_dirty = true;
                        }
                        if completed
                            .file_ids
                            .iter()
                            .any(|id| !post.files.iter().any(|file| &file.id == id))
                        {
                            self.delivery_errors.insert(
                                key,
                                "The message was sent, but the server omitted an attachment."
                                    .into(),
                            );
                        } else {
                            self.delivery_errors.remove(&key);
                        }
                        return;
                    }
                    _ => {
                        self.delivery_errors.insert(
                            key.clone(),
                            "The post may be delivered. Couldn’t confirm the saved attempt.".into(),
                        );
                    }
                }
            }
            Err(error) if status(error) == Some(401) => {
                self.expired();
                return;
            }
            Err(error)
                if !recovery
                    && !error.may_have_sent()
                    && !matches!(status(error), Some(403 | 404)) =>
            {
                if self.remove_attempt(&key, &id) {
                    self.delivery_errors.insert(key, error.to_string());
                    return;
                }
            }
            _ => {}
        }
        if let Some(attempt) = self.workspace.drafts.attempts.get_mut(&key) {
            attempt.checking = false;
        }
    }

    fn discard(&mut self, key: Destination, expected_id: &str) {
        if self
            .workspace
            .selection
            .destination(key.root.is_some())
            .as_ref()
            != Some(&key)
        {
            return;
        }
        let Some(id) = self
            .workspace
            .drafts
            .attempts
            .get(&key)
            .filter(|pending| !pending.checking && pending.id == expected_id)
            .map(|pending| pending.id.clone())
        else {
            return;
        };
        if self.remove_attempt(&key, &id) {
            self.delivery_errors.remove(&key);
        }
    }

    fn remove_attempt(&mut self, key: &Destination, id: &str) -> bool {
        let removed = self.store.as_mut().is_some_and(|store| {
            matches!(
                store.discard_send(&key.room, key.root.as_deref(), id),
                Ok(true)
            )
        });
        if removed {
            self.workspace.drafts.attempts.remove(key);
            self.attachments.remove(key);
            self.restored_files.remove(key);
            self.load_draft_attachments(key);
        } else {
            self.error =
                "Couldn’t remove the saved send attempt. The draft is still available.".into();
        }
        removed
    }

    fn reconcile(&mut self) {
        let keys: Vec<_> = self
            .workspace
            .drafts
            .attempts
            .iter()
            .filter(|(_, attempt)| !attempt.checking)
            .map(|(key, _)| key.clone())
            .collect();
        for key in keys {
            self.recover(key);
        }
    }

    fn recover(&mut self, key: Destination) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let Some(attempt) = self
            .workspace
            .drafts
            .attempts
            .get_mut(&key)
            .filter(|attempt| !attempt.checking)
        else {
            return;
        };
        attempt.checking = true;
        let id = attempt.id.clone();
        let epoch = self.epoch;
        self.jobs.spawn(async move {
            let result = client.recover_send(&key.room, &id).await;
            Job::Delivery(epoch, key, id, result, true)
        });
    }

    fn can_remember_emoji_in(&self, room: &str) -> bool {
        // Team removal can retire a room without an explicit room denial.
        self.workspace.known_rooms.contains(room) && !self.denied.contains_key(room)
    }

    fn remember_emoji(&mut self, glyphs: &[&'static str]) {
        if !glyphs.is_empty()
            && let Some(writer) = &self.writer
        {
            self.recent_emoji = LocalState::merged_recent_emoji(&self.recent_emoji, glyphs);
            writer.record_emoji(glyphs);
        }
    }

    fn advance_membership_revision(&mut self) {
        let revision = self.membership_revision.wrapping_add(1);
        self.notification_access.set(revision);
        self.membership_revision = revision;
    }

    fn snapshot(&self) -> Snapshot {
        // Detaching advances the visit revision while its client slot is retired.
        self.notification_access.set(self.membership_revision);
        let view = &self.workspace;
        let selection = &view.selection;
        let account = self.client.as_ref().map(|client| &client.me().username);
        let user_id = self
            .client
            .as_ref()
            .map(|client| client.me().id.as_str())
            .unwrap_or_default();
        let channel = selection.destination(false);
        let thread = selection.destination(true);
        let destination = |reply: bool| {
            if reply {
                thread.as_ref()
            } else {
                channel.as_ref()
            }
        };
        let draft = |reply| {
            destination(reply)
                .and_then(|key| view.drafts.entries.get(key).cloned())
                .unwrap_or_default()
        };
        let delivery = |reply| {
            destination(reply)
                .and_then(|key| view.drafts.attempts.get(key))
                .map(|attempt| DeliveryState {
                    attempt: attempt.id.as_str().into(),
                    busy: attempt.checking,
                })
                .unwrap_or_default()
        };
        let files = |reply| {
            destination(reply)
                .map(|key| self.visible_draft_files(key))
                .unwrap_or_default()
        };
        let uploading = |reply| {
            destination(reply).is_some_and(|key| {
                self.uploads.contains(key) || self.attachment_checks.contains(key)
            })
        };
        let messages: Vec<&str> = [false, true]
            .into_iter()
            .filter_map(destination)
            .filter_map(|key| self.delivery_errors.get(key).map(String::as_str))
            .chain(
                [false, true]
                    .into_iter()
                    .filter_map(destination)
                    .filter_map(|key| self.draft_attachment_error(key)),
            )
            .chain(
                [false, true]
                    .into_iter()
                    .filter_map(destination)
                    .filter_map(|key| self.uploads.notice(key)),
            )
            .chain([&*self.error, &*self.read_error, &*self.storage_error])
            .chain(self.owner_handoff_warning.then_some(OWNER_HANDOFF_WARNING))
            .filter(|entry| !entry.is_empty())
            .collect();
        let error = messages.join("\n");
        let favorite_candidates: HashSet<_> = view
            .rooms
            .iter()
            .filter(|room| !room.direct && room.team_id == selection.team)
            .map(|room| room.id.as_str())
            .collect();
        let favorites: Vec<_> = self
            .favorites
            .iter()
            .flatten()
            .filter(|id| favorite_candidates.contains(id.as_str()))
            .cloned()
            .collect();
        let selected_favorite = selection
            .room
            .as_ref()
            .is_some_and(|id| favorites.contains(id));
        let can_favorite = self.favorites.is_some()
            && selection
                .room
                .as_ref()
                .is_some_and(|id| favorite_candidates.contains(id.as_str()));
        Snapshot {
            workspace_withheld: false,
            local_editor: None,
            sidebar_categories: self.sidebar_categories_panel(),
            forward: self.forward_panel(),
            posting: self.posting_restrictions(),
            draft_panel: self.draft_panel(),
            retained_drafts: self.retained_draft_panel(),
            recent_emoji: self.recent_emoji.clone(),
            epoch: self.epoch,
            intent: self.intent,
            history_address: self.history_address(),
            history_finished: self
                .history_result
                .as_ref()
                .is_some_and(|(intent, _)| *intent == self.intent),
            channel_panel: self.channel_panel(),
            thread_revision: self.thread_revision,
            post_revision: self.post_revision,
            visible_post_revision: self.visible_post_revision,
            membership_revision: self.membership_revision,
            notification_access: Some(self.notification_access.clone()),
            denied_rooms: Arc::clone(&self.denied),
            post_access_online: self.live_online,
            history_visible: self.active_context.is_none()
                && self.history.room == selection.room
                && (self.workspace.posts.len() >= HISTORY_PAGE
                    || self.history.end
                    || self.history.requested > HISTORY_PAGE),
            history_loading: self.history.job.is_some(),
            history_can_load: self.can_load_history(),
            history_label: if self.history.job.is_some() {
                "Loading older posts…"
            } else if self.history.error {
                "Retry older posts"
            } else if self.history.end {
                "Beginning of channel"
            } else if self.workspace.posts.len() >= HISTORY_MAX {
                "History window full · Search for older posts"
            } else {
                "Load older posts"
            }
            .into(),
            signed_in: account.is_some(),
            resumed_remembered: self
                .session
                .as_ref()
                .filter(|_| {
                    !self.managed_runtime
                        && (!self.retained_review.manual_sign_in || self.first_manual_add)
                })
                .and_then(Binding::remembered_handle)
                .cloned(),
            busy: self.auth_busy || (view.teams.is_empty() && self.directory_job.is_some()),
            mfa_required: self.mfa_attempt.is_some(),
            account: account.cloned().unwrap_or_default(),
            server: self
                .client
                .as_ref()
                .map(|client| client.server().to_owned())
                .unwrap_or_default(),
            team: view
                .teams
                .iter()
                .find(|team| team.id == selection.team)
                .map(|team| team.name.clone())
                .unwrap_or_default(),
            channel: view
                .rooms
                .iter()
                .find(|room| Some(&room.id) == selection.room.as_ref())
                .map(|room| room.name.clone())
                .unwrap_or_default(),
            status: self.status.clone(),
            error,
            selection: selection.clone(),
            teams: view
                .teams
                .iter()
                .map(|team| (team.id.clone(), team.name.clone()))
                .collect(),
            rooms: view
                .rooms
                .iter()
                .map(|room| RoomLine {
                    id: room.id.clone(),
                    name: room.name.clone(),
                    detail: room.detail.clone(),
                    unread: room.unread.min(i32::MAX as u32) as i32,
                    mentions: room.mentions.min(i32::MAX as u32) as i32,
                    last_post_at: room.last_post_at,
                    direct: room.direct,
                })
                .collect(),
            favorites,
            can_favorite,
            selected_favorite,
            favorite_pending: self.favorite_pending,
            posts: view
                .posts
                .iter()
                .map(|post| post_line(post, user_id))
                .collect(),
            replies: view
                .replies
                .iter()
                .map(|post| post_line(post, user_id))
                .collect(),
            draft: draft(false),
            reply_draft: draft(true),
            thread_parent: self.root_post.as_ref().map(|post| post_line(post, user_id)),
            draft_files: files(false),
            reply_files: files(true),
            draft_uploading: uploading(false),
            reply_uploading: uploading(true),
            draft_upload: destination(false).and_then(|key| self.uploads.status(key)),
            reply_upload: destination(true).and_then(|key| self.uploads.status(key)),
            cancelled_upload: self.uploads.last_cancelled,
            channel_delivery: delivery(false),
            thread_delivery: delivery(true),
        }
    }
}

fn post_line(post: &Post, user_id: &str) -> PostLine {
    let initials = post
        .author
        .split(|ch: char| !ch.is_alphanumeric())
        .filter_map(|word| word.chars().next())
        .take(2)
        .flat_map(char::to_uppercase)
        .collect();
    PostLine {
        id: post.id.clone(),
        author: post.author.clone(),
        body: post.body.clone(),
        time: post_time(post.created_at),
        initials,
        replies: post.reply_count.min(i32::MAX as u32) as i32,
        mine: post.user_id == user_id,
        pinned: post.pinned,
        edited: post.edited_at != 0,
        system: post.system,
        files: post.files.clone(),
        reactions: post.reactions.clone(),
    }
}

fn status(error: Error) -> Option<u16> {
    match error {
        Error::Http(status) => Some(status.as_u16()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn quit_checks_queued_drafts_before_stop_and_can_retry_the_same_text() {
        use super::*;
        let base = tempfile::tempdir().unwrap();
        let path = base.path().join("data");
        let moved = base.path().join("offline");
        let open = || LocalState::open_at(&path, "https://preview.invalid", "editor").unwrap();
        let mut controller = Controller {
            writer: Some(DraftWriter::start(open(), || {}).unwrap()),
            ..Controller::default()
        };
        let key = Destination {
            room: "room".into(),
            root: Some("thread".into()),
        };
        let check = |controller: &mut Controller| {
            let (response, result) = tokio::sync::oneshot::channel();
            controller.command(Command::CheckDrafts(response));
            result.blocking_recv().unwrap()
        };
        assert!(check(&mut controller));
        std::fs::rename(&path, &moved).unwrap();
        std::fs::write(&path, b"volume unavailable").unwrap();
        let draft = Draft {
            text: "Последнее изменение".into(),
            edit: 1,
        };
        controller.workspace.drafts.edit(&key, draft.clone());
        controller.persist_draft(&key);
        assert!(!check(&mut controller));
        assert_eq!(controller.workspace.drafts.entries[&key], draft);
        std::fs::remove_file(&path).unwrap();
        std::fs::rename(&moved, &path).unwrap();
        assert!(check(&mut controller));
        assert_eq!(open().draft("room", Some("thread")), draft.text);
        controller.writer = None;
        controller
            .workspace
            .drafts
            .entries
            .get_mut(&key)
            .unwrap()
            .text = "edited again".into();
        controller.persist_draft(&key);
        assert!(!check(&mut controller));
        controller.reset();
        assert!(check(&mut controller));
    }

    #[test]
    fn explicit_unread_waits_for_a_late_read_and_resumes_only_after_leaving() {
        let mut order = super::ReadOrder::default();
        assert!(order.request_unread("alpha".into(), "post".into()));
        assert!(!order.request_unread("alpha".into(), "other".into()));
        assert!(order.blocks_auto_read("alpha"));
        assert_eq!(order.next_unread(true), None);
        assert_eq!(
            order.next_unread(false),
            Some(("alpha".into(), "post".into()))
        );
        order.observe_room(Some("alpha"));
        assert!(order.blocks_auto_read("alpha")); // same room after thread switch or new post
        order.observe_room(Some("beta"));
        assert!(!order.blocks_auto_read("beta"));
        order.observe_room(Some("alpha"));
        assert!(!order.blocks_auto_read("alpha"));
    }

    #[test]
    fn queued_unread_is_not_lost_to_navigation() {
        let mut order = super::ReadOrder::default();
        assert!(order.request_unread("alpha".into(), "post".into()));
        order.observe_room(Some("beta"));
        assert!(order.blocks_auto_read("beta")); // pending mutation wins the lane
        assert_eq!(order.next_unread(true), None);
        assert_eq!(
            order.next_unread(false),
            Some(("alpha".into(), "post".into()))
        );
        assert!(!order.blocks_auto_read("beta"));
    }

    use super::*;

    #[test]
    fn post_time_keeps_local_wall_time_without_allocating_a_snapshot_label() {
        assert_eq!(std::mem::size_of::<PostTime>(), 4);
        for millis in [
            i64::MIN,
            -86_400_001,
            -1,
            0,
            1_710_053_999_999,
            1_710_054_000_000,
            1_730_613_599_999,
            1_730_613_600_000,
            i64::MAX,
        ] {
            let t = post_time(millis);
            if let Some(stamp) = DateTime::from_timestamp_millis(millis) {
                let expected = stamp
                    .with_timezone(&Local)
                    .format("%m-%d %H:%M")
                    .to_string();
                assert_eq!(
                    format!("{:02}-{:02} {:02}:{:02}", t.month, t.day, t.hour, t.minute),
                    expected,
                    "timestamp {millis}"
                );
            } else {
                assert_eq!(t, PostTime::default());
            }
        }
    }

    pub(super) fn directory_fixture(team: &str, ids: &[&str]) -> Directory {
        Directory {
            teams: ["alpha", "beta"]
                .into_iter()
                .map(|id| Team {
                    id: id.into(),
                    name: id.into(),
                })
                .collect(),
            selected: team.into(),
            rooms: ids
                .iter()
                .map(|&id| Room {
                    id: id.into(),
                    name: id.into(),
                    detail: String::new(),
                    last_post_at: 0,
                    direct: false,
                    unread: 0,
                    mentions: 0,
                    team_id: team.into(),
                })
                .collect(),
        }
    }

    #[test]
    fn directory_refresh_preserves_selection_and_revises_once_for_multiple_missing_ids() {
        let mut controller = Controller::default();
        controller.install_directory(directory_fixture(
            "alpha",
            &["gone", "selected", "keep", "gone", "keep"],
        ));
        controller.workspace.select_room(Some("selected".into()));
        controller.workspace.select_thread(Some("thread".into()));
        controller.workspace.known_rooms.insert("offscreen".into());
        let revision = controller.membership_revision;
        let selection = controller.workspace.selection.clone();

        controller.install_directory(directory_fixture(
            "alpha",
            &["keep", "added", "selected", "gone", "gone"],
        ));
        assert_eq!(controller.membership_revision, revision);
        assert_eq!(controller.workspace.selection, selection);

        // The previous visible directory still loses this ID even when it is
        // already absent from the set of rooms known to the draft editor.
        controller.workspace.known_rooms.remove("selected");
        controller.read_error = "Previous read error".into();
        controller.install_directory(directory_fixture("alpha", &["added", "keep", "keep"]));
        assert_eq!(controller.membership_revision, revision + 1);
        assert_eq!(
            controller.workspace.selection.room.as_deref(),
            Some("added")
        );
        assert!(controller.workspace.selection.root.is_none());
        assert_eq!(
            controller
                .workspace
                .rooms
                .iter()
                .map(|room| room.id.as_str())
                .collect::<Vec<_>>(),
            ["added", "keep", "keep"]
        );
        assert_eq!(
            controller.workspace.known_rooms,
            HashSet::from(["added".into(), "keep".into(), "offscreen".into()])
        );
        assert!(controller.read_error.is_empty());
        assert_eq!(controller.status, "Online · checking for updates");

        controller.workspace.known_rooms.remove("added");
        controller.install_directory(directory_fixture("alpha", &["keep", "keep"]));
        assert_eq!(controller.membership_revision, revision + 2);
    }

    #[test]
    fn directory_refresh_keeps_other_team_rooms_known_after_explicit_team_change() {
        let mut controller = Controller::default();
        controller.install_directory(directory_fixture("alpha", &["alpha-room"]));
        let revision = controller.membership_revision;
        controller.select_team("beta".into());
        controller.install_directory(directory_fixture("beta", &["beta-room"]));
        assert_eq!(controller.workspace.selection.team, "beta");
        assert_eq!(
            controller.workspace.selection.room.as_deref(),
            Some("beta-room")
        );
        assert_eq!(controller.membership_revision, revision);
        assert_eq!(
            controller.workspace.known_rooms,
            HashSet::from(["alpha-room".into(), "beta-room".into()])
        );
    }

    #[test]
    fn access_loss_survives_switching_the_controller_team_before_the_ui_catches_up() {
        let mut controller = Controller::default();
        controller.install_directory(directory_fixture("alpha", &["private", "other"]));
        let initial = controller.snapshot();
        controller.select_team("beta".into());
        controller.install_directory(directory_fixture("beta", &["unrelated"]));
        assert!(controller.live_event(Some(LiveEvent::MembershipChanged(Some("private".into())))));
        let revoked = controller.snapshot();
        assert!(initial.denied_rooms.is_empty());
        assert_eq!(revoked.selection.team, "beta");
        assert_eq!(revoked.membership_revision, initial.membership_revision + 1);
        assert!(revoked.denied_rooms.contains_key("private"));
        assert!(controller.live_event(Some(LiveEvent::MembershipChanged(Some("other".into())))));
        assert!(!revoked.denied_rooms.contains_key("other"));
        assert_eq!(controller.snapshot().denied_rooms.len(), 2);
    }

    #[test]
    fn access_loss_from_history_or_team_removal_advances_the_membership_revision() {
        for status in ["403", "404"] {
            let mut controller = Controller::default();
            controller.install_directory(directory_fixture("alpha", &["private", "other"]));
            let selection = controller.workspace.selection.clone();
            let revision = controller.membership_revision;
            controller.install_view(selection, Err(Error::Http(status.parse().unwrap())), None);
            assert_eq!(
                controller.membership_revision,
                revision + 1,
                "HTTP {status}"
            );
            assert_eq!(
                controller.workspace.selection.room.as_deref(),
                Some("other")
            );
        }
        // Shared DM identifiers may survive the automatic switch of team.
        let mut controller = Controller::default();
        controller.install_directory(directory_fixture("alpha", &["direct"]));
        let revision = controller.membership_revision;
        let mut remaining = directory_fixture("beta", &["direct"]);
        remaining.teams.retain(|team| team.id == "beta");
        controller.install_directory(remaining);
        assert_eq!(controller.membership_revision, revision + 1);
    }

    #[test]
    fn restarting_verification_discards_the_pending_sign_in() {
        let mut controller = Controller::default();
        let epoch = controller.begin_auth("Signing in…");
        let attempt = SignInAttempt {
            server: "https://mattermost.example.com".into(),
            login: "fixture-user".into(),
            secret: "fixture-password".into(),
        };
        controller.mfa_attempt = Some(Arc::new(attempt));

        controller.complete(Job::Auth(
            epoch,
            Err(Error::InvalidInput("Enter a six-digit verification code.")),
            None,
            None,
        ));
        assert!(controller.snapshot().mfa_required);

        controller.command(Command::CancelVerification(epoch));
        controller.command(Command::Verify(epoch, "123456".into()));
        controller.complete(Job::Auth(epoch, Err(Error::Transport), None, None));

        assert!(!controller.snapshot().mfa_required);
        assert!(controller.jobs.is_empty());
        assert!(controller.error.is_empty());
    }

    #[test]
    fn verification_keeps_credentials_only_for_retryable_errors() {
        let bad_request = "400".parse().unwrap();
        let unauthorized = "401".parse().unwrap();
        let rate_limited = "429".parse().unwrap();
        for (error, retryable) in [
            (Error::MfaCodeRejected(bad_request), true),
            (Error::MfaCodeRejected(unauthorized), true),
            (Error::Transport, true),
            (Error::Http(rate_limited), true),
            (Error::Http(bad_request), false),
            (Error::Http(unauthorized), false),
            (Error::MissingToken, false),
        ] {
            let mut controller = Controller::default();
            let epoch = controller.begin_auth("Signing in…");
            controller.mfa_attempt = Some(Arc::new(SignInAttempt {
                server: "https://mattermost.example.com".into(),
                login: "fixture-user".into(),
                secret: "fixture-password".into(),
            }));

            controller.complete(Job::Auth(epoch, Err(error), None, None));

            assert_eq!(controller.snapshot().mfa_required, retryable, "{error:?}");
            assert!(!controller.snapshot().busy);
        }
    }

    pub(super) fn history_post(id: &str, timestamp: i64, room: &str) -> Post {
        Post {
            id: id.into(),
            channel_id: room.into(),
            root_id: String::new(),
            user_id: "writer".into(),
            author: "writer".into(),
            body: id.into(),
            created_at: timestamp,
            edited_at: 0,
            pinned: false,
            system: false,
            reply_count: 0,
            pending_id: String::new(),
            files: Vec::new(),
            reactions: Vec::new(),
        }
    }

    #[test]
    fn older_page_ignores_overlap_wrong_room_and_newer_rows() {
        let mut current = vec![
            history_post("cursor", 10, "room"),
            history_post("recent", 12, "room"),
        ];
        assert_eq!(
            merge_older(
                &mut current,
                vec![
                    history_post("cursor", 10, "room"),
                    history_post("old", 2, "room"),
                    history_post("old", 2, "room"),
                    history_post("foreign", 1, "other"),
                    history_post("new", 14, "room"),
                    history_post("older", 8, "room"),
                ],
                "room"
            ),
            2
        );
        assert_eq!(
            current
                .iter()
                .map(|post| post.id.as_str())
                .collect::<Vec<_>>(),
            ["old", "older", "cursor", "recent"]
        );
    }

    #[test]
    fn historical_window_remains_bounded_under_overlapping_input() {
        let mut current: Vec<_> = (100..279)
            .map(|n| history_post(&n.to_string(), n, "r"))
            .collect();
        assert_eq!(
            merge_older(
                &mut current,
                vec![history_post("1", 1, "r"), history_post("99", 99, "r")],
                "r"
            ),
            1
        );
        assert_eq!(current.len(), HISTORY_MAX);
        assert_eq!(current[0].id, "99");
    }

    #[test]
    fn automatic_receipt_cache_expires_on_leaving_the_room() {
        let mut controller = Controller::default();
        controller.workspace.select_room(Some("alpha".into()));
        let original = ("alpha".to_owned(), "latest".to_owned());
        controller.mark_read = Some(original.clone());

        controller.workspace.select_thread(Some("thread".into()));
        controller.observe_read_room();
        assert_eq!(controller.mark_read.as_ref(), Some(&original));

        controller.workspace.select_room(Some("beta".into()));
        controller.observe_read_room();
        controller.workspace.select_room(Some("alpha".into()));
        controller.observe_read_room();
        assert!(controller.mark_read.is_none());
    }

    #[test]
    fn read_requires_recent_continuous_visibility_of_the_exact_rendered_route() {
        let mut selection = Selection::default();
        selection.room(Some("channel".into()));
        let now = Instant::now();
        let mut visible = VisibleRoom {
            epoch: 7,
            intent: 10,
            selection: selection.clone(),
            latest_post: "newest-rendered".into(),
            since: now - READ_DWELL,
            sampled: now,
        };
        assert!(visible.ready(7, 10, &selection, "newest-rendered", now));
        assert!(!visible.ready(8, 10, &selection, "newest-rendered", now));
        // Returning to the same room still requires a sample from the new visit.
        assert!(!visible.ready(7, 11, &selection, "newest-rendered", now));
        assert!(!visible.ready(7, 10, &selection, "received-but-not-rendered", now));
        selection.thread(Some("thread".into()));
        assert!(!visible.ready(7, 10, &selection, "newest-rendered", now));
        assert!(!visible.ready(
            7,
            10,
            &visible.selection,
            "newest-rendered",
            now + VISIBILITY_FRESHNESS + Duration::from_millis(1)
        ));
        visible.since = now;
        assert!(!visible.ready(7, 10, &visible.selection, "newest-rendered", now));
    }

    #[test]
    fn a_newer_navigation_intent_fences_old_completions_before_the_actor_applies_it() {
        let navigation = Navigation::default();
        let old = navigation.fetch_add(1, Ordering::AcqRel) + 1;
        let latest = navigation.fetch_add(1, Ordering::AcqRel) + 1;
        assert!(!navigation_is_current(&navigation, old));
        assert!(navigation_is_current(&navigation, latest));
    }
}

fn navigation_is_current(navigation: &Navigation, intent: u64) -> bool {
    navigation.load(Ordering::Acquire) == intent
}

#[cfg(test)]
#[path = "controller_send_test.rs"]
mod send_tests;
#[cfg(test)]
pub(crate) use send_tests::credentials::{
    SharedProfile as ShutdownTestProfile, set_shared_active_if,
    spawn_with_catalog as spawn_with_test_catalog,
};
