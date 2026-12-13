use super::{channel_directory::MembershipAddStamp, *};
use mm_client::{ForwardError, ForwardPost, ForwardTarget};
use std::sync::atomic::AtomicU8;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Source {
    Channel,
    Reply,
    Parent,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Origin {
    pub source: Source,
    pub id: String,
    pub epoch: u64,
    pub intent: u64,
    pub membership: u64,
    pub selection: Selection,
}

impl Origin {
    pub(crate) fn matches(&self, view: &Snapshot, intent: u64) -> bool {
        view.signed_in
            && view.post_access_online
            && view.epoch == self.epoch
            && view.intent == intent
            && self.intent == intent
            && view.membership_revision == self.membership
            && view.selection == self.selection
            && self.selection.room.as_ref().is_some_and(|id| {
                !view.denied_rooms.contains_key(id) && view.rooms.iter().any(|room| &room.id == id)
            })
            && self.visible_post(view).is_some()
    }

    pub(crate) fn visible_post<'a>(&self, view: &'a Snapshot) -> Option<&'a PostLine> {
        match self.source {
            Source::Channel => view.posts.iter().find(|post| post.id == self.id),
            Source::Reply => view.replies.iter().find(|post| post.id == self.id),
            Source::Parent => view
                .thread_parent
                .as_ref()
                .filter(|post| post.id == self.id),
        }
    }
}

#[derive(Default)]
pub(crate) struct Gate(AtomicU8);

impl Gate {
    const OPEN: u8 = 0;
    const ACCEPTED: u8 = 1;
    const CANCELLED: u8 = 2;

    fn open(&self) -> bool {
        self.0.load(Ordering::Acquire) == Self::OPEN
    }

    fn claim(&self) -> bool {
        self.0
            .compare_exchange(
                Self::OPEN,
                Self::ACCEPTED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    pub(crate) fn accepted(&self) -> bool {
        self.0.load(Ordering::Acquire) == Self::ACCEPTED
    }

    pub(crate) fn cancel(&self) {
        let _ = self.0.compare_exchange(
            Self::OPEN,
            Self::CANCELLED,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
}

pub(crate) enum Action {
    Open(u64, Origin, Arc<Gate>),
    Confirm(u64, String),
    Cancel(u64),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Issue {
    Access,
    Changed,
    Occupied,
    Storage,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Panel {
    pub id: u64,
    pub targets: Arc<Vec<ForwardTarget>>,
    pub busy: bool,
    pub issue: Option<Issue>,
    pub prepared: Option<u64>,
}

struct Flow {
    origin: Origin,
    post: ForwardPost,
    gate: Arc<Gate>,
    job: Option<AbortHandle>,
    target: Option<String>,
}

#[derive(Default)]
pub(super) struct State {
    flow: Option<Flow>,
    panel: Panel,
}

impl State {
    pub(super) fn close(&mut self) {
        if let Some(mut flow) = self.flow.take() {
            flow.gate.cancel();
            if let Some(job) = flow.job.take() {
                job.abort();
            }
        }
        self.panel = Panel::default();
    }
}

pub(super) enum Completion {
    Targets(u64, std::result::Result<Vec<ForwardTarget>, ForwardError>),
    Link(u64, String, std::result::Result<String, ForwardError>),
    MembershipMissing(MissingMembership),
}

#[derive(Clone)]
pub(super) struct MissingMembership {
    epoch: u64,
    revision: u64,
    team: String,
    room: String,
    add_stamp: MembershipAddStamp,
}

impl Completion {
    fn observed(self, mut missing: mpsc::Receiver<MissingMembership>) -> Job {
        Job::Forward(missing.try_recv().map_or(self, Self::MembershipMissing))
    }
}

impl Controller {
    pub(super) fn forward_panel(&self) -> Panel {
        self.forward.panel.clone()
    }

    fn forward_post(&self, origin: &Origin) -> Option<ForwardPost> {
        let room = origin.selection.room.as_deref()?;
        let root = origin.selection.root.as_deref();
        let post = match origin.source {
            Source::Channel => self
                .workspace
                .posts
                .iter()
                .find(|post| post.id == origin.id),
            Source::Reply => self
                .workspace
                .replies
                .iter()
                .find(|post| post.id == origin.id && root == Some(post.root_id.as_str())),
            Source::Parent if root == Some(origin.id.as_str()) => {
                self.root_post.as_ref().filter(|post| post.id == origin.id)
            }
            Source::Parent => None,
        }?;
        (post.channel_id == room && !post.id.is_empty()).then(|| ForwardPost::from(post))
    }

    fn forward_room(&self, team: &str, room: &str) -> bool {
        !self.denied.contains_key(room)
            && self.workspace.known_rooms.contains(room)
            && self.workspace.rooms.iter().any(|candidate| {
                candidate.id == room && !candidate.direct && candidate.team_id == team
            })
    }

    fn forward_origin_current(&self, origin: &Origin) -> bool {
        self.current(origin.epoch)
            && self.live_online
            && origin.intent == self.intent
            && self.navigation.load(Ordering::Acquire) == origin.intent
            && self.membership_revision == origin.membership
            && self.workspace.selection == origin.selection
            && self
                .workspace
                .teams
                .iter()
                .any(|team| team.id == origin.selection.team)
            && origin.selection.room.as_ref().is_some_and(|id| {
                !self.denied.contains_key(id)
                    && self
                        .workspace
                        .rooms
                        .iter()
                        .any(|candidate| candidate.id == *id)
            })
    }

    fn forward_is_current(&self, flow: &Flow) -> bool {
        flow.gate.open()
            && self.forward_origin_current(&flow.origin)
            && self.forward_post(&flow.origin).as_ref() == Some(&flow.post)
    }

    pub(super) fn reconcile_forward(&mut self) {
        if self
            .forward
            .flow
            .as_ref()
            .is_some_and(|flow| !self.forward_is_current(flow))
        {
            self.forward.close();
        }
    }

    pub(super) fn forward_source_changed(&mut self, room: Option<&str>) {
        if self
            .forward
            .flow
            .as_ref()
            .is_some_and(|flow| room.is_none_or(|id| id == flow.post.channel_id))
        {
            self.forward.close();
        }
    }

    pub(super) fn forward_channel_changed(&mut self, room: &str) -> bool {
        if self.forward.flow.as_ref().is_some_and(|flow| {
            flow.post.channel_id == room
                || flow.target.as_deref() == Some(room)
                || self
                    .forward
                    .panel
                    .targets
                    .iter()
                    .any(|target| target.id == room)
        }) {
            self.forward.close();
            return true;
        }
        false
    }

    pub(super) fn forward_action(&mut self, action: Action) {
        match action {
            Action::Open(id, origin, gate) => self.open_forward(id, origin, gate),
            Action::Confirm(id, target) => self.confirm_forward(id, target),
            Action::Cancel(id) if self.forward.panel.id == id => self.forward.close(),
            Action::Cancel(_) => {}
        }
    }

    fn observe_forward_membership(
        &mut self,
        client: Client,
        team: &str,
        rooms: &[&str],
    ) -> (Client, mpsc::Receiver<MissingMembership>) {
        let checks: Vec<_> = rooms
            .iter()
            .map(|&room| MissingMembership {
                epoch: self.epoch,
                revision: self.membership_revision,
                team: team.to_owned(),
                room: room.to_owned(),
                add_stamp: self.membership_add_stamp(team, room),
            })
            .collect();
        // Each Forward job stops at its first failed membership check.
        let (sender, receiver) = mpsc::channel(1);
        let client = client.on_missing_membership(move |room| {
            if let Some(check) = checks.iter().find(|check| check.room == room) {
                let _ = sender.try_send(check.clone());
            }
        });
        (client, receiver)
    }

    fn open_forward(&mut self, id: u64, origin: Origin, gate: Arc<Gate>) {
        let Some(client) = self
            .client
            .clone()
            .filter(|_| gate.open() && self.forward_origin_current(&origin))
        else {
            return;
        };
        let Some(post) = self.forward_post(&origin) else {
            return;
        };
        self.forward.close();
        self.forward.panel = Panel {
            id,
            ..Panel::default()
        };
        let team = origin.selection.team.clone();
        let room = post.channel_id.clone();
        let job = if self.forward_room(&team, &room) {
            self.forward.panel.busy = true;
            let (client, missing) = self.observe_forward_membership(client, &team, &[&room]);
            Some(self.jobs.spawn(async move {
                Completion::Targets(id, client.forward_targets(&team, &room).await)
                    .observed(missing)
            }))
        } else {
            self.forward.panel.issue = Some(Issue::Access);
            None
        };
        self.forward.flow = Some(Flow {
            origin,
            post,
            gate,
            job,
            target: None,
        });
    }

    fn confirm_forward(&mut self, id: u64, room: String) {
        let Some(flow) = self.forward.flow.as_ref().filter(|flow| {
            self.forward.panel.id == id && !self.forward.panel.busy && self.forward_is_current(flow)
        }) else {
            return;
        };
        let team = flow.origin.selection.team.clone();
        let Some(target) = self
            .forward
            .panel
            .targets
            .iter()
            .find(|target| target.id == room)
            .filter(|_| self.forward_room(&team, &room))
            .cloned()
        else {
            self.forward.panel.issue = Some(Issue::Access);
            return;
        };
        let Some(client) = self.client.clone() else {
            return;
        };
        let post = flow.post.clone();
        let selected = room.clone();
        let (client, missing) =
            self.observe_forward_membership(client, &team, &[&post.channel_id, &target.id]);
        let job = self.jobs.spawn(async move {
            let result = client.prepare_forward_link(&team, &post, &target).await;
            Completion::Link(id, room, result).observed(missing)
        });
        let flow = self.forward.flow.as_mut().unwrap();
        flow.target = Some(selected);
        flow.job = Some(job);
        self.forward.panel.busy = true;
        self.forward.panel.issue = None;
    }

    pub(super) fn complete_forward(&mut self, completion: Completion) {
        let id = match &completion {
            Completion::Targets(id, _) | Completion::Link(id, _, _) => *id,
            Completion::MembershipMissing(proof) => {
                // The HTTP evidence belongs to the session, even if the
                // picker closed or a different navigation is in flight.
                if self.current(proof.epoch) && !self.denied.contains_key(&proof.room) {
                    self.reject_room_membership_with_stamp(
                        &proof.room,
                        &proof.team,
                        Some(proof.revision),
                        Some(&proof.add_stamp),
                    );
                }
                return;
            }
        };
        let Some(flow) = self
            .forward
            .flow
            .as_ref()
            .filter(|flow| self.forward.panel.id == id && self.forward_is_current(flow))
        else {
            return;
        };
        if let Completion::Link(_, room, _) = &completion
            && flow.target.as_ref() != Some(room)
        {
            return;
        }
        let team = flow.origin.selection.team.clone();
        let source = flow.post.channel_id.clone();
        let flow = self.forward.flow.as_mut().unwrap();
        flow.job = None;
        self.forward.panel.busy = false;
        match completion {
            Completion::Targets(_, Ok(mut targets)) => {
                targets
                    .retain(|target| target.id != source && self.forward_room(&team, &target.id));
                targets.sort_unstable_by(|a, b| {
                    (&a.name, &a.handle, &a.id).cmp(&(&b.name, &b.handle, &b.id))
                });
                // Reject ambiguous directory rows. The label identifies the
                // same channel as the exact ID sent back by the picker.
                let mut ids = HashMap::new();
                let mut handles = HashMap::new();
                for target in &targets {
                    *ids.entry(target.id.clone()).or_insert(0) += 1;
                    *handles.entry(target.handle.clone()).or_insert(0) += 1;
                }
                targets.retain(|target| ids[&target.id] == 1 && handles[&target.handle] == 1);
                self.forward.panel.targets = Arc::new(targets);
            }
            Completion::Link(_, room, Ok(link)) => {
                if self.forward_room(&team, &source) && self.forward_room(&team, &room) {
                    self.install_forward_draft(id, room, link);
                } else {
                    self.forward.close();
                }
            }
            Completion::Targets(_, Err(ForwardError::Changed)) => {
                self.forward.panel.issue = Some(Issue::Access);
            }
            Completion::Targets(_, Err(error)) | Completion::Link(_, _, Err(error)) => {
                self.forward.panel.issue = Some(match error {
                    ForwardError::Changed => Issue::Changed,
                    ForwardError::Access(_) => Issue::Access,
                    ForwardError::Membership { room, error } => {
                        if error.status() == Some(403) {
                            self.revoke_room(&room);
                        }
                        Issue::Access
                    }
                });
            }
            Completion::MembershipMissing(_) => unreachable!("handled before checking the picker"),
        }
    }

    fn forward_draft_revision(&self, key: &Destination) -> std::result::Result<u64, Issue> {
        if self.unreadable_drafts.contains(key) {
            return Err(Issue::Storage);
        }
        if self.workspace.drafts.attempts.contains_key(key)
            || self.uploads.contains(key)
            || self.attachment_checks.contains(key)
        {
            return Err(Issue::Occupied);
        }
        let Some(store) = self
            .store
            .as_ref()
            .filter(|_| self.writer.is_some() && !self.storage_failed)
        else {
            return Err(Issue::Storage);
        };
        let (saved_text, saved_files, pending) = store
            .draft_with_pending_send(&key.room, None)
            .map_err(|_| Issue::Storage)?;
        let editor = self.workspace.drafts.entries.get(key);
        if !saved_text.is_empty()
            || !saved_files.is_empty()
            || pending.is_some()
            || editor.is_some_and(|draft| !draft.text.is_empty())
            || self
                .attachments
                .get(key)
                .is_some_and(|files| !files.is_empty())
        {
            return Err(Issue::Occupied);
        }
        editor
            .map_or(Some(1), |draft| draft.edit.checked_add(1))
            .ok_or(Issue::Storage)
    }

    fn install_forward_draft(&mut self, id: u64, room: String, link: String) {
        let key = Destination { room, root: None };
        let edit = match self.forward_draft_revision(&key) {
            Ok(edit) => edit,
            Err(issue) => {
                self.forward.panel.issue = Some(issue);
                return;
            }
        };
        let flow = self.forward.flow.as_ref().unwrap();
        let old_intent = flow.origin.intent;
        let new_intent = old_intent.wrapping_add(1);
        if !flow.gate.claim()
            || self
                .navigation
                .compare_exchange(old_intent, new_intent, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            || !self.accept_navigation(self.epoch, new_intent)
        {
            self.forward.close();
            return;
        }
        self.forward.flow = None;
        self.forward.panel = Panel {
            id,
            prepared: Some(new_intent),
            ..Panel::default()
        };
        self.workspace.drafts.edit(
            &key,
            Draft {
                text: format!("<{link}>\n\n"),
                edit,
            },
        );
        self.persist_draft(&key);
        self.select_room(key.room);
    }
}

#[cfg(test)]
#[path = "forward_test.rs"]
mod tests;
