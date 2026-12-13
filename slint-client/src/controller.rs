pub(crate) mod channel_directory;
mod downloads;
#[cfg(test)]
#[path = "controller/downloads_test.rs"]
mod downloads_test;
mod draft_attachments;
pub(crate) mod drafts_panel;
pub(crate) mod forward;
#[cfg(test)]
#[path = "controller/media_access_test.rs"]
mod media_access_test;
#[path = "navigation_history/controller.rs"]
mod navigation_history;
pub(crate) mod posting_access;
pub(crate) mod sidebar_categories;
mod uploads;
use uploads::Uploads;
pub(crate) use uploads::{AttachmentScope, UploadStatus};

use crate::workspace::{Attempt, Destination, Draft, Selection, Workspace};
use crate::{DeliveryState, draft_io::DraftWriter, room_membership::removed_room_ids};
use chrono::{DateTime, Datelike, Local, Timelike};
use draft_attachments::AttachmentCheck;
use local_state::{ConfirmedSend, LocalState, PendingSend};
#[cfg(not(test))]
use local_state::{forget_session, load_session, save_session};
#[cfg(test)]
use send_tests::credentials::{forget_session, load_session, open_account, save_session};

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

#[cfg(not(test))]
fn open_account(server: &str, user: &str) -> local_state::Result<LocalState> {
    LocalState::open(server, user)
}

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

pub(crate) enum Command {
    SidebarCategories(u64, String, sidebar_categories::Action),
    Forward(forward::Action),
    DraftPanel(u64, u64, drafts_panel::Action),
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
    pub sidebar_categories: sidebar_categories::Panel,
    pub forward: forward::Panel,
    pub posting: posting_access::Restrictions,
    pub draft_panel: drafts_panel::Panel,
    pub epoch: u64,
    pub intent: u64,
    pub history_address: Option<crate::navigation_history::Address>,
    pub history_finished: bool,
    pub thread_revision: u64,
    pub post_revision: u64,
    pub visible_post_revision: u64,
    pub membership_revision: u64,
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
    Channel(channel_directory::Completion),
    Auth(u64, Result<Client>, bool, Option<SignInAttempt>),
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
    Read(u64, Result<()>),
    PostingAccess(
        posting_access::Check,
        Option<mm_client::ChannelPostingAccess>,
    ),
    Unread(u64, String, Result<()>),
    Original(OriginalRequest, Result<Box<(Directory, OpenOriginal)>>),
    History(navigation_history::Completion),
    Upload(u64, u64, String, std::result::Result<FileInfo, FileError>),
    DraftFiles(AttachmentCheck, Result<Vec<Option<FileInfo>>>),
    Download(downloads::Completion),
    Delivery(u64, Destination, String, Result<Option<Post>>, bool),
}

struct SignInAttempt {
    server: String,
    login: String,
    secret: String,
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

struct Controller {
    client: Option<Client>,
    store: Option<LocalState>,
    recent_emoji: Vec<String>,
    writer: Option<DraftWriter>,
    unwritten_edits: HashMap<Destination, String>,
    unreadable_drafts: HashSet<Destination>,
    storage_failed: bool,
    retired: Option<LocalState>,
    clear_saved_session: bool,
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
    receipt_job: Option<AbortHandle>,
    read_order: ReadOrder,
    root_post: Option<Post>,
    auth_busy: bool,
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
    delivery_errors: HashMap<Destination, String>,
}

impl Default for Controller {
    fn default() -> Self {
        Self {
            client: None,
            store: None,
            recent_emoji: Vec::new(),
            writer: None,
            unwritten_edits: HashMap::new(),
            unreadable_drafts: HashSet::new(),
            storage_failed: false,
            retired: None,
            clear_saved_session: false,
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
            receipt_job: None,
            read_order: ReadOrder::default(),
            root_post: None,
            auth_busy: false,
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
    notification_events: mpsc::Sender<(u64, u64, mm_client::NotificationEvent)>,
) {
    let (io_errors, mut failed_saves) = mpsc::unbounded_channel();
    let mut controller = Controller {
        io_errors,
        slot,
        navigation,
        visibility,
        posting_visibility,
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
                    // A quick quit after explicit sign-out must not cancel its bounded request.
                    if let Some(job) = controller.logout.take() {
                        let _ = job.await;
                    }
                    break
                },
                Some(command) => { controller.command(command); true }
            },
            result = async { controller.logout.as_mut().unwrap().await }, if controller.logout.is_some() => {
                controller.complete_logout(result.unwrap_or(false));
                true
            },
            job = controller.jobs.join_next(), if !controller.jobs.is_empty() => {
                if let Some(Ok(job)) = job { controller.complete(job); }
                true
            },
            event = async {
                match controller.live.as_mut() {
                    Some(receiver) => receiver.recv().await,
                    None => pending().await,
                }
            } => controller.live_event(event),
            error = failed_saves.recv() => {
                if error == Some(controller.epoch) {
                    controller.storage_error = "Couldn’t save a draft to disk. The text is still in the editor.".into();
                    true
                } else { false }
            },
            _ = timer.tick() => { controller.tick(); false }
        };
        if changed {
            controller.cancel_inaccessible_upload();
            controller.close_channel_panel_if_moved();
            controller.reconcile_sidebar_categories();
            controller.reconcile_draft_panel();
            controller.reconcile_forward();
            controller.restore_visible_attachments();
            let view = controller.snapshot();
            if last.as_deref() != Some(&view) {
                let view = Arc::new(view);
                publish(Arc::clone(&view));
                last = Some(view);
            }
        }
    }
}

impl Controller {
    fn command(&mut self, command: Command) {
        match command {
            Command::CheckDrafts(response) => {
                let _ = response.send(self.drafts_ready_for_exit());
            }
            Command::Forward(action) => self.forward_action(action),
            Command::DraftPanel(epoch, intent, action) => {
                self.draft_panel_action(epoch, intent, action)
            }
            Command::Resume if self.logout.is_none() => match load_session() {
                Ok(Some(saved)) => {
                    let epoch = self.begin_auth("Restoring session…");
                    self.jobs.spawn(async move {
                        Job::Auth(
                            epoch,
                            Client::resume_saved(
                                &saved.server,
                                &saved.token,
                                &saved.user_id,
                                saved.login_session,
                            )
                            .await,
                            false,
                            None,
                        )
                    });
                }
                Ok(None) => {}
                Err(_) => {
                    self.error = "Couldn’t read the saved session. You can sign in again.".into()
                }
            },
            Command::Login {
                server,
                login,
                secret,
            } if self.client.is_none() && !self.auth_busy && self.mfa_attempt.is_none() => {
                if !self.finish_sign_out(forget_session) {
                    return;
                }
                let epoch = self.begin_auth("Signing in…");
                self.jobs.spawn(async move {
                    let result = Client::login(&server, &login, &secret).await;
                    let attempt = (!login.is_empty()
                        && matches!(result, Err(Error::MfaRequired(_))))
                    .then_some(SignInAttempt {
                        server,
                        login,
                        secret,
                    });
                    Job::Auth(epoch, result, true, attempt)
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
                    let result = Client::login_with_mfa(
                        &attempt.server,
                        &attempt.login,
                        &attempt.secret,
                        &code,
                    )
                    .await;
                    Job::Auth(epoch, result, true, None)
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
            Command::SignOut(epoch) if self.current(epoch) => self.sign_out(forget_session),
            _ => {}
        }
    }

    fn current(&self, epoch: u64) -> bool {
        self.epoch == epoch && self.client.is_some()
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
        self.forward.close();
        self.posting_access.invalidate();
        self.close_draft_panel();
        self.epoch += 1;
        self.intent = self.navigation.load(Ordering::Acquire);
        self.jobs.abort_all();
        self.downloads.cancel_all();
        self.live = None;
        self.client = None;
        self.store = None;
        self.recent_emoji.clear();
        self.writer = None;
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
        self.delivery_errors.clear();
    }

    fn sign_out(&mut self, forget: impl FnOnce() -> local_state::Result<()>) {
        let Some(client) = self.client.take() else {
            return;
        };
        self.retired = self.store.take();
        self.clear_saved_session = true;
        self.reset();
        self.finish_sign_out(forget);
        if client.is_login_session() {
            self.auth_busy = true;
            self.status = "Signing out on the server…".into();
            self.logout = Some(tokio::spawn(async move {
                client.logout_current_login().await.is_ok()
            }));
        } else {
            self.status = "Local sign-out only. The server token was left unchanged.".into();
        }
    }

    fn complete_logout(&mut self, confirmed: bool) {
        self.logout = None;
        self.auth_busy = false;
        self.status = if confirmed {
            "Server confirmed sign-out."
        } else {
            "Couldn’t confirm sign-out. The server session may still be active."
        }
        .into();
    }

    fn finish_sign_out(&mut self, forget: impl FnOnce() -> local_state::Result<()>) -> bool {
        let retained = self
            .retired
            .as_mut()
            .is_some_and(|store| store.erase_account().is_err());
        if !retained {
            self.retired = None;
        }
        if self.clear_saved_session && forget().is_ok() {
            self.clear_saved_session = false;
        }
        if retained || self.clear_saved_session {
            self.error = "Sign-out cleanup failed. Sign in again to retry removing this account’s local data and credential.".into();
            return false;
        }
        true
    }

    fn expired(&mut self) {
        self.reset();
        self.error = "Your session expired. Sign in again to continue your saved drafts.".into();
        if forget_session().is_err() {
            self.error
                .push_str(" The saved sign-in could not be removed.");
        }
    }

    fn complete(&mut self, job: Job) {
        match job {
            Job::Forward(completion) => self.complete_forward(completion),
            Job::PostingAccess(check, access) => self.complete_posting_access(check, access),
            Job::History(completion) => self.complete_history(completion),
            Job::SidebarCategories(completion) => self.complete_sidebar_categories(completion),
            Job::DraftPanel(completion) => self.complete_draft_panel(completion),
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
            Job::Auth(epoch, result, remember, attempt) if self.epoch == epoch => {
                self.auth_busy = false;
                match result {
                    Ok(client) => {
                        self.mfa_attempt = None;
                        if remember
                            && save_session(
                                client.server(),
                                &client.me().id,
                                client.token(),
                                client.is_login_session(),
                            )
                            .is_err()
                        {
                            self.storage_error =
                                "Signed in for this session. The sign-in could not be saved."
                                    .into();
                        }
                        match open_account(client.server(), &client.me().id) {
                            Ok(store) => {
                                self.recent_emoji = store.recent_emoji().unwrap_or_default();
                                self.store = Some(store);
                                let epoch = self.epoch;
                                let errors = self.io_errors.clone();
                                let writer = open_account(client.server(), &client.me().id)
                                    .ok()
                                    .and_then(|store| {
                                        DraftWriter::start(store, move || {
                                            let _ = errors.send(epoch);
                                        })
                                        .ok()
                                    });
                                if writer.is_none() {
                                    self.storage_error = "Couldn’t start draft storage. Sending is paused for this session.".into();
                                    self.storage_failed = true;
                                }
                                self.writer = writer;
                            }
                            Err(_) => {
                                self.storage_error =
                                    "Drafts can’t be saved on this device for this session.".into()
                            }
                        }
                        self.live = Some(client.subscribe());
                        *self.slot.lock().unwrap() = Some((client.clone(), self.epoch));
                        self.client = Some(client);
                        self.restore_attempts();
                        self.reconcile();
                        self.status = "Connecting…".into();
                        self.refresh_directory();
                    }
                    Err(error) => {
                        self.status.clear();
                        if let Some(attempt) = attempt {
                            self.mfa_attempt = Some(Arc::new(attempt));
                            return;
                        }
                        if !matches!(
                            error,
                            Error::MfaCodeRejected(_) | Error::InvalidInput(_) | Error::Transport
                        ) && !matches!(status(error), Some(408 | 429 | 500..=599))
                        {
                            self.mfa_attempt = None;
                        }
                        if !remember && status(error) == Some(401) {
                            self.expired();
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
                    Ok(directory) => self.install_directory(directory),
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
                self.view_job = None;
                if navigation_is_current(&self.navigation, intent) {
                    self.install_view(selection, posts, replies);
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
            Job::Read(epoch, result) if self.current(epoch) => {
                self.receipt_job = None;
                match result {
                    Ok(()) => self.invalidate_directory(),
                    Err(error) if status(error) == Some(401) => self.expired(),
                    Err(_) => self.mark_read = None,
                }
            }
            Job::Unread(epoch, room, result) if self.current(epoch) => {
                self.receipt_job = None;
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
            Job::Original(request, result)
                if self.current(request.epoch)
                    && self.navigation.load(Ordering::Acquire) == request.intent =>
            {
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
                self.membership_revision = self.membership_revision.wrapping_add(1);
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
                    self.downloads.cancel_all();
                    self.posting_access.invalidate();
                    self.membership_revision = self.membership_revision.wrapping_add(1);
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
                    self.membership_revision = self.membership_revision.wrapping_add(1);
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
                if room.is_some() && room == self.workspace.selection.room {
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
        self.maybe_check_posting(now);
        self.observe_read_room();
        self.maybe_mark_unread();
        self.maybe_mark_read(now);
        if self.directory_job.is_none() && (self.directory_dirty || now >= self.next_directory) {
            self.refresh_directory();
        }
        if self.view_job.is_none()
            && self.history.job.is_none()
            && navigation_is_current(&self.navigation, self.intent)
            && (self.view_dirty || now >= self.next_view)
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
        self.membership_revision = self.membership_revision.wrapping_add(1);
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
            self.membership_revision = self.membership_revision.wrapping_add(1);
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
        if self.history.job.is_some() {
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
        let generation = self.view_generation.load(Ordering::Acquire);
        self.view_revision = self.view_revision.wrapping_add(1);
        let revision = self.view_revision;
        self.view_job = Some(self.jobs.spawn(async move {
            let (posts, replies) = tokio::join!(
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

    fn allow_room(&mut self, room: &str) {
        self.channels.membership_rechecks.remove(room);
        if self.denied.contains_key(room) {
            Arc::make_mut(&mut self.denied).remove(room);
        }
    }

    fn revoke_room(&mut self, room: &str) {
        self.downloads.revoke_room(room);
        self.channels.membership_rechecks.remove(room);
        // Both the live event and a denied history fetch retire old results.
        self.membership_revision = self.membership_revision.wrapping_add(1);
        let selected = self.workspace.selection.room.as_deref() == Some(room);
        if self.workspace.known_rooms.remove(room) || selected {
            Arc::make_mut(&mut self.denied)
                .insert(room.into(), self.workspace.selection.team.clone());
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
        if self.workspace.selection.room.as_ref() != Some(&room)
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
        let Some(client) = self.client.clone() else {
            return;
        };
        let Some((room, post)) = self.read_order.next_unread(self.receipt_job.is_some()) else {
            return;
        };
        let epoch = self.epoch;
        self.receipt_job = Some(self.jobs.spawn(async move {
            Job::Unread(epoch, room, client.mark_channel_unread_from(&post).await)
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
        if self.active_context.is_some()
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
        self.mark_read = Some(mark);
        self.receipt_job = Some(self.jobs.spawn(async move {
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
            Job::Read(epoch, result)
        }));
    }

    fn is_readable(&self, selection: &Selection, latest: &str, now: Instant) -> bool {
        self.visibility
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|view| view.ready(self.epoch, self.intent, selection, latest, now))
    }

    fn open_original(&mut self, intent: u64, id: String, thread: bool) {
        self.read_original(OriginalRequest {
            epoch: self.epoch,
            membership: self.membership_revision,
            intent,
            id,
            include_thread: thread,
            retried: false,
        });
    }

    fn read_original(&mut self, request: OriginalRequest) {
        if self.navigation.load(Ordering::Acquire) != request.intent {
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
        self.open_job = Some(self.jobs.spawn(async move {
            let result = async {
                let original = if request.include_thread {
                    client.open_followed_original(&request.id).await?
                } else {
                    client.open_original(&request.id).await?
                };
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
            Job::Original(request, result)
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
            .is_some_and(|writer| writer.edit(key.clone(), draft.text.clone()))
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
        if self.writer.as_ref().is_some_and(|writer| !writer.fence()) {
            return false;
        }
        if self.unwritten_edits.is_empty() {
            return true;
        }
        // Startup can fail before a writer exists. Only an authenticated
        // session may reopen storage. Retain any existing generation fence.
        if self.store.is_none()
            && let Some(client) = &self.client
        {
            self.store = open_account(client.server(), &client.me().id).ok();
        }
        let Some(store) = self.store.as_mut() else {
            return false;
        };
        self.unwritten_edits.retain(|key, original| {
            let Some(current) = self.workspace.drafts.entries.get(key) else {
                return true;
            };
            let saved = store
                .recover_draft(&key.room, key.root.as_deref(), original, &current.text)
                .unwrap_or(false);
            if saved {
                self.unreadable_drafts.remove(key);
            }
            !saved
        });
        self.unwritten_edits.is_empty()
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

    fn snapshot(&self) -> Snapshot {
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
            sidebar_categories: self.sidebar_categories_panel(),
            forward: self.forward_panel(),
            posting: self.posting_restrictions(),
            draft_panel: self.draft_panel(),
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
            true,
            None,
        ));
        assert!(controller.snapshot().mfa_required);

        controller.command(Command::CancelVerification(epoch));
        controller.command(Command::Verify(epoch, "123456".into()));
        controller.complete(Job::Auth(epoch, Err(Error::Transport), true, None));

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

            controller.complete(Job::Auth(epoch, Err(error), true, None));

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
