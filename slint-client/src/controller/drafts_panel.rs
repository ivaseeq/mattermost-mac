use super::*;
use local_state::{DraftDiscard, DraftListEntry};

#[cfg(test)]
#[path = "drafts_panel_test.rs"]
mod tests;

const PAGE_SIZE: usize = 12;

pub(crate) type EditorGuard = Box<dyn Fn() -> bool + Send>;
pub(crate) type PanelGuard = Arc<std::sync::atomic::AtomicBool>;

pub(crate) enum Action {
    Show(PanelGuard),
    Close(PanelGuard),
    Refresh,
    More,
    Open(String),
    Prepare(String, EditorGuard),
    Cancel(String),
    Confirm(String, PanelGuard),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Panel {
    pub visible: bool,
    pub busy: bool,
    pub more: bool,
    pub message: String,
    pub rows: Vec<Row>,
    pub confirmation: String,
    pub confirmation_label: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Row {
    pub id: String,
    pub title: String,
    pub detail: String,
    pub pending: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct Scope {
    epoch: u64,
    membership: u64,
    intent: u64,
    selection: Selection,
}

struct Confirm {
    id: String,
    key: Destination,
    editor: Option<Draft>,
    editor_current: EditorGuard,
    disk: DraftDiscard,
    confirming: Option<PanelGuard>,
}

struct PanelJob {
    task: AbortHandle,
    thread_rooms: HashSet<String>,
}

#[derive(Default)]
pub(super) struct State {
    scope: Option<Scope>,
    guard: Option<PanelGuard>,
    job: Option<PanelJob>,
    request: u64,
    candidates: std::collections::VecDeque<DraftListEntry>,
    destinations: HashMap<String, Destination>,
    panel: Panel,
    confirm: Option<Confirm>,
    learned: Option<(u64, Selection)>,
}

pub(super) enum Outcome {
    Page(Vec<(Destination, Row)>, bool),
    Route(Destination, Directory),
    Discard,
}

pub(super) struct Completion {
    request: u64,
    result: Result<Outcome>,
}

impl State {
    fn close(&mut self) {
        if let Some(job) = self.job.take() {
            job.task.abort();
        }
        if let Some(guard) = self.guard.take() {
            guard.store(false, Ordering::Release);
        }
        self.request = self.request.wrapping_add(1);
        self.scope = None;
        self.candidates.clear();
        self.destinations.clear();
        self.panel = Panel::default();
        self.confirm = None;
    }
}

impl Controller {
    fn draft_panel_scope(&self) -> Scope {
        Scope {
            epoch: self.epoch,
            membership: self.membership_revision,
            intent: self.intent,
            selection: self.workspace.selection.clone(),
        }
    }

    pub(super) fn reconcile_draft_panel(&mut self) {
        if self.draft_panel.scope.is_some()
            && (!navigation_is_current(&self.navigation, self.intent)
                || self.draft_panel.scope.as_ref() != Some(&self.draft_panel_scope())
                || !self
                    .draft_panel
                    .guard
                    .as_ref()
                    .is_some_and(|guard| guard.load(Ordering::Acquire)))
        {
            self.draft_panel.close();
        }
    }

    pub(super) fn close_draft_panel(&mut self) {
        self.draft_panel.close();
    }

    pub(super) fn draft_panel(&self) -> Panel {
        self.draft_panel.panel.clone()
    }

    pub(super) fn draft_panel_action(&mut self, epoch: u64, intent: u64, action: Action) {
        self.reconcile_draft_panel();
        if !self.current(epoch)
            || self.intent != intent
            || !navigation_is_current(&self.navigation, intent)
        {
            if let Action::Show(guard) = action {
                guard.store(false, Ordering::Release);
            }
            return;
        }
        match action {
            Action::Show(guard) => {
                if !guard.load(Ordering::Acquire) {
                    return;
                }
                self.draft_panel.close();
                self.draft_panel.scope = Some(self.draft_panel_scope());
                self.draft_panel.guard = Some(guard);
                self.draft_panel.panel.visible = true;
                self.load_draft_list();
            }
            Action::Close(guard)
                if self
                    .draft_panel
                    .guard
                    .as_ref()
                    .is_some_and(|active| Arc::ptr_eq(active, &guard)) =>
            {
                self.draft_panel.close()
            }
            Action::Cancel(id) if self.draft_panel.panel.confirmation == id => {
                if let Some(job) = self.draft_panel.job.take() {
                    job.task.abort();
                    self.draft_panel.request = self.draft_panel.request.wrapping_add(1);
                }
                self.draft_panel.panel.busy = false;
                self.clear_draft_confirmation();
                self.draft_panel.confirm = None;
            }
            _ if !self.draft_panel.panel.visible || self.draft_panel.job.is_some() => {}
            Action::Confirm(id, guard) => self.confirm_draft_discard(&id, guard),
            _ if self.draft_panel.confirm.is_some() => {}
            Action::Refresh => self.load_draft_list(),
            Action::More => self.load_draft_page(),
            Action::Open(id) => self.open_draft_row(&id),
            Action::Prepare(id, editor_current) => self.prepare_draft_discard(&id, editor_current),
            _ => {}
        }
    }

    fn run_draft_panel_job(
        &mut self,
        thread_rooms: impl IntoIterator<Item = String>,
        job: impl Future<Output = Result<Outcome>> + Send + 'static,
    ) {
        self.draft_panel.panel.busy = true;
        self.draft_panel.panel.message.clear();
        self.draft_panel.request = self.draft_panel.request.wrapping_add(1);
        let request = self.draft_panel.request;
        let task = self.jobs.spawn(async move {
            Job::DraftPanel(Completion {
                request,
                result: job.await,
            })
        });
        self.draft_panel.job = Some(PanelJob {
            task,
            thread_rooms: thread_rooms.into_iter().collect(),
        });
    }

    fn load_draft_list(&mut self) {
        self.draft_panel.destinations.clear();
        self.draft_panel.panel.rows.clear();
        self.draft_panel.panel.more = false;
        self.draft_panel.candidates.clear();
        if !self.fence_drafts() {
            self.draft_panel.panel.message = "Couldn’t save drafts before opening the list.".into();
            return;
        }
        match self.store.as_ref().map(LocalState::list_drafts) {
            Some(Ok(entries)) => {
                self.draft_panel.candidates = entries.into();
                self.load_draft_page();
            }
            _ => self.draft_panel.panel.message = "Couldn’t read saved drafts.".into(),
        }
    }

    fn load_draft_page(&mut self) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let count = PAGE_SIZE.min(self.draft_panel.candidates.len());
        let entries = self
            .draft_panel
            .candidates
            .drain(..count)
            .collect::<Vec<_>>();
        self.draft_panel.panel.more = !self.draft_panel.candidates.is_empty();
        if entries.is_empty() {
            return;
        }
        let thread_rooms: Vec<_> = entries
            .iter()
            .filter(|entry| entry.address.root_id.is_some())
            .map(|entry| entry.address.room_id.clone())
            .collect();
        self.run_draft_panel_job(thread_rooms, async move {
            let teams = Arc::new(client.teams().await?);
            let mut checks = JoinSet::new();
            for (index, entry) in entries.into_iter().enumerate() {
                let client = client.clone();
                let teams = teams.clone();
                checks.spawn(async move { (index, verify_row(&client, &teams, entry).await) });
            }
            let mut rows = Vec::new();
            let mut incomplete = false;
            while let Some(job) = checks.join_next().await {
                let Ok((index, result)) = job else {
                    incomplete = true;
                    continue;
                };
                match result {
                    Ok(row) => rows.push((index, row)),
                    Err(error) if error.is_unauthorized() => return Err(error),
                    Err(error) if matches!(status(error), Some(403 | 404)) => {}
                    Err(_) => incomplete = true,
                }
            }
            rows.sort_unstable_by_key(|(index, _)| *index);
            Ok(Outcome::Page(
                rows.into_iter().map(|(_, row)| row).collect(),
                incomplete,
            ))
        });
    }

    fn open_draft_row(&mut self, id: &str) {
        let (Some(key), Some(client)) = (
            self.draft_panel.destinations.get(id).cloned(),
            self.client.clone(),
        ) else {
            return;
        };
        let team = self.workspace.selection.team.clone();
        self.run_draft_panel_job(key.root.is_some().then(|| key.room.clone()), async move {
            let directory = draft_directory(&client, &key, &team).await?;
            Ok(Outcome::Route(key, directory))
        });
    }

    fn prepare_draft_discard(&mut self, id: &str, editor_current: EditorGuard) {
        let Some(key) = self.draft_panel.destinations.get(id).cloned() else {
            return;
        };
        if !editor_current() || self.draft_busy(&key) || !self.fence_drafts() {
            self.draft_panel.panel.message =
                "The draft is busy or has changed. Refresh and try again.".into();
            return;
        }
        let token = self.store.as_ref().and_then(|store| {
            store
                .prepare_draft_discard(&key.room, key.root.as_deref())
                .ok()
                .flatten()
        });
        let Some(disk) = token else {
            self.draft_panel.panel.message =
                "This draft changed or has a pending send. Refresh and try again.".into();
            return;
        };
        let id = Uuid::new_v4().simple().to_string();
        self.draft_panel.panel.message.clear();
        self.draft_panel.panel.confirmation_label = self
            .draft_panel
            .panel
            .rows
            .iter()
            .find(|row| self.draft_panel.destinations.get(&row.id) == Some(&key))
            .map(|row| format!("{} · {}", row.title, row.detail))
            .unwrap_or_default();
        self.draft_panel.panel.confirmation = id.clone();
        self.draft_panel.confirm = Some(Confirm {
            id,
            editor: self.workspace.drafts.entries.get(&key).cloned(),
            key,
            editor_current,
            disk,
            confirming: None,
        });
    }

    fn clear_draft_confirmation(&mut self) {
        self.draft_panel.panel.confirmation.clear();
        self.draft_panel.panel.confirmation_label.clear();
    }

    fn confirm_draft_discard(&mut self, id: &str, guard: PanelGuard) {
        let (Some(confirm), Some(client)) = (&mut self.draft_panel.confirm, self.client.clone())
        else {
            return;
        };
        if confirm.id != id || !guard.load(Ordering::Acquire) {
            return;
        }
        let key = confirm.key.clone();
        confirm.confirming = Some(guard);
        self.run_draft_panel_job(key.root.is_some().then(|| key.room.clone()), async move {
            client
                .verify_draft_location(&key.room, key.root.as_deref())
                .await?;
            Ok(Outcome::Discard)
        });
    }

    fn draft_busy(&self, key: &Destination) -> bool {
        self.uploads.contains(key)
            || self.attachment_checks.contains(key)
            || self.workspace.drafts.attempts.contains_key(key)
    }

    fn finish_draft_discard(&mut self) {
        let Some(confirm) = self.draft_panel.confirm.take() else {
            return;
        };
        self.clear_draft_confirmation();
        let key = confirm.key;
        let Some(guard) = confirm.confirming else {
            return;
        };
        if self.draft_busy(&key)
            || self.workspace.drafts.entries.get(&key) != confirm.editor.as_ref()
            || !self.fence_drafts()
            || !(confirm.editor_current)()
        {
            self.draft_panel.panel.message = "The draft changed. Refresh and try again.".into();
            return;
        }
        self.reconcile_draft_panel();
        if !self.draft_panel.panel.visible || !guard.load(Ordering::Acquire) {
            return;
        }
        match self
            .store
            .as_mut()
            .map(|store| store.discard_draft(&confirm.disk))
        {
            Some(Ok(true)) => {
                if let Some(editor) = self.workspace.drafts.entries.get_mut(&key) {
                    editor.text.clear();
                }
                self.attachments.remove(&key);
                self.restored_files.remove(&key);
                self.delivery_errors.remove(&key);
                self.draft_panel
                    .panel
                    .rows
                    .retain(|row| self.draft_panel.destinations.get(&row.id) != Some(&key));
                self.draft_panel
                    .destinations
                    .retain(|_, target| target != &key);
                self.draft_panel.panel.message = "Draft discarded.".into();
            }
            _ => {
                self.draft_panel.panel.message =
                    "Couldn’t discard this draft. Refresh and check its current state.".into()
            }
        }
    }

    pub(super) fn complete_draft_panel(&mut self, completion: Completion) {
        self.reconcile_draft_panel();
        if self.draft_panel.job.is_none() || self.draft_panel.request != completion.request {
            return;
        }
        self.draft_panel.job = None;
        self.draft_panel.panel.busy = false;
        match completion.result {
            Ok(Outcome::Page(rows, incomplete)) => {
                for (key, row) in rows {
                    self.draft_panel.destinations.insert(row.id.clone(), key);
                    self.draft_panel.panel.rows.push(row);
                }
                if incomplete {
                    self.draft_panel.panel.message =
                        "Some drafts couldn’t be checked. Refresh to try again.".into();
                }
            }
            Ok(Outcome::Route(key, directory)) => self.install_draft_route(key, directory),
            Ok(Outcome::Discard) => self.finish_draft_discard(),
            Err(error) if error.is_unauthorized() => self.expired(),
            Err(error) => {
                self.draft_panel.confirm = None;
                self.clear_draft_confirmation();
                if matches!(status(error), Some(403 | 404)) {
                    self.draft_panel.panel.rows.clear();
                    self.draft_panel.destinations.clear();
                    self.draft_panel.panel.more = false;
                }
                self.draft_panel.panel.message =
                    "Couldn’t verify access to this draft. Refresh and try again.".into();
            }
        }
    }

    fn install_draft_route(&mut self, key: Destination, directory: Directory) {
        if !self.fence_drafts() {
            self.draft_panel.panel.message =
                "Couldn’t save the current editor before opening the draft.".into();
            return;
        }
        self.reconcile_draft_panel();
        if !self.draft_panel.panel.visible {
            return;
        }
        let Some(store) = &self.store else { return };
        let Ok((text, files, pending)) =
            store.draft_with_pending_send(&key.room, key.root.as_deref())
        else {
            self.draft_panel.panel.message =
                "Couldn’t read this draft. Refresh and try again.".into();
            return;
        };
        self.reconcile_draft_panel();
        if !self.draft_panel.panel.visible {
            return;
        }
        if text.trim().is_empty()
            && files.is_empty()
            && pending.is_none()
            && !self
                .workspace
                .drafts
                .attempts
                .get(&key)
                .is_some_and(|attempt| attempt.checking)
        {
            self.sync_open_draft_attempt(&key, None);
            self.draft_panel.panel.message =
                "This draft is no longer saved. Refresh the list.".into();
            return;
        }
        let intent = self.intent.wrapping_add(1);
        if self
            .navigation
            .compare_exchange(self.intent, intent, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
            || !self.accept_navigation(self.epoch, intent)
        {
            self.close_draft_panel();
            return;
        }
        self.close_draft_panel();
        if let Some(job) = self.directory_job.take() {
            job.abort();
        }
        self.directory_id = self.directory_id.wrapping_add(1);
        if self.workspace.selection.team != directory.selected {
            self.favorites = None;
            self.cancel_favorites_read();
        }
        self.workspace.selection.team = directory.selected;
        self.workspace.teams = directory.teams;
        self.workspace.install_rooms(directory.rooms);
        self.denied.remove(&key.room);
        self.workspace
            .drafts
            .entries
            .entry(key.clone())
            .or_default()
            .text = text;
        self.sync_open_draft_attempt(&key, pending);
        self.attachments.remove(&key);
        self.restored_files.remove(&key);
        self.workspace.select_room(Some(key.room));
        self.workspace.select_thread(key.root);
        self.active_context = None;
        self.error.clear();
        self.read_error.clear();
        self.refresh_favorites();
        self.restart_view();
    }

    fn sync_open_draft_attempt(&mut self, key: &Destination, pending: Option<PendingSend>) {
        let existing = self.workspace.drafts.attempts.get(key);
        // A live job still owns this revision even if another handle changed
        // its reservation. Preserve its delivery fence until it completes.
        if existing.is_some_and(|attempt| attempt.checking)
            || existing.map(|attempt| &attempt.id) == pending.as_ref().map(|send| &send.pending_id)
        {
            return;
        }
        self.delivery_errors.remove(key);
        if let Some(send) = pending {
            self.workspace.drafts.attempts.insert(
                key.clone(),
                Attempt {
                    id: send.pending_id,
                    draft: Draft {
                        text: send.body,
                        edit: 0,
                    },
                    checking: false,
                },
            );
        } else {
            self.workspace.drafts.attempts.remove(key);
        }
    }

    pub(super) fn remember_open_drafts(&mut self) {
        let selection = &self.workspace.selection;
        if self.view_ready.as_ref() != Some(selection)
            || self
                .draft_panel
                .learned
                .as_ref()
                .is_some_and(|(membership, learned)| {
                    *membership == self.membership_revision && learned == selection
                })
        {
            return;
        }
        let Some(writer) = &self.writer else { return };
        let Some(channel) = selection.destination(false) else {
            return;
        };
        if !self
            .workspace
            .rooms
            .iter()
            .any(|room| room.id == channel.room)
            || self.denied.contains_key(&channel.room)
            || (selection.root.is_some() && self.root_post.is_none())
        {
            return;
        }
        writer.remember(channel);
        if let Some(key) = selection.destination(true) {
            writer.remember(key);
        }
        self.draft_panel.learned = Some((self.membership_revision, selection.clone()));
    }

    pub(super) fn draft_post_changed(&mut self, room: Option<&str>) {
        if !self.draft_panel.panel.visible {
            return;
        }
        let affected_room = |key: &str| room.is_none_or(|room| key == room);
        if self
            .draft_panel
            .job
            .as_ref()
            .is_some_and(|job| job.thread_rooms.iter().any(|key| affected_room(key)))
        {
            self.close_draft_panel();
            return;
        }
        let affected_thread = |key: &Destination| key.root.is_some() && affected_room(&key.room);
        self.draft_panel
            .destinations
            .retain(|_, key| !affected_thread(key));
        self.draft_panel
            .panel
            .rows
            .retain(|row| self.draft_panel.destinations.contains_key(&row.id));
        if self
            .draft_panel
            .confirm
            .as_ref()
            .is_some_and(|confirm| affected_thread(&confirm.key))
        {
            self.draft_panel.confirm = None;
            self.clear_draft_confirmation();
        }
    }
}

async fn verify_row(
    client: &Client,
    teams: &[Team],
    entry: DraftListEntry,
) -> Result<(Destination, Row)> {
    let key = Destination {
        room: entry.address.room_id,
        root: entry.address.root_id,
    };
    let location = client
        .verify_draft_location(&key.room, key.root.as_deref())
        .await?;
    let title = if location.room.team_id.is_empty() && location.room.direct {
        location.room.name
    } else {
        let team = teams
            .iter()
            .find(|team| team.id == location.room.team_id)
            .ok_or(Error::InvalidInput(
                "This draft’s team is no longer available.",
            ))?;
        format!("{} · {}", team.name, location.room.name)
    };
    let detail = match location.thread_label {
        Some(label) if !label.is_empty() => format!("Thread · {label}"),
        Some(_) => "Thread draft".into(),
        None => "Channel draft".into(),
    };
    Ok((
        key,
        Row {
            id: Uuid::new_v4().simple().to_string(),
            title,
            detail,
            pending: entry.has_pending_send,
        },
    ))
}

async fn draft_directory(
    client: &Client,
    key: &Destination,
    current_team: &str,
) -> Result<Directory> {
    let location = client
        .verify_draft_location(&key.room, key.root.as_deref())
        .await?;
    let teams = client.teams().await?;
    let team_id = if location.room.direct && location.room.team_id.is_empty() {
        teams
            .iter()
            .find(|team| team.id == current_team)
            .or_else(|| teams.first())
    } else {
        teams.iter().find(|team| team.id == location.room.team_id)
    };
    let selected = team_id
        .map(|team| team.id.clone())
        .ok_or(Error::InvalidInput(
            "This draft’s team is no longer available.",
        ))?;
    let rooms = client.rooms(&selected).await?;
    let verified = client
        .verify_draft_location(&key.room, key.root.as_deref())
        .await?;
    if verified.room.team_id != location.room.team_id
        || verified.room.direct != location.room.direct
        || !rooms
            .iter()
            .any(|room| room.id == key.room && room.team_id == verified.room.team_id)
    {
        return Err(Error::InvalidInput(
            "This draft’s conversation is no longer available.",
        ));
    }
    Ok(Directory {
        teams,
        selected,
        rooms,
    })
}
