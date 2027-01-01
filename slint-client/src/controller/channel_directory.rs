use super::{Controller, DIRECTORY_REFRESH, Job, Result, navigation_is_current};
use crate::workspace::Selection;
use mm_client::{
    ChannelEdit, ChannelMemberPermissions, ChannelText, ChannelVisibility, Client, Error, Me, Room,
    RosterMember,
};
use std::{
    collections::HashMap,
    sync::{Arc, Weak},
};
use tokio::{task::AbortHandle, time::Instant};

#[cfg(test)]
#[path = "channel_directory/confirmed_leave_test.rs"]
mod confirmed_leave_test;
#[cfg(test)]
#[path = "channel_directory/membership_rejoin_test.rs"]
mod membership_rejoin_test;
#[cfg(test)]
#[path = "channel_directory/mute_access_loss_test.rs"]
mod mute_access_loss_test;

#[cfg(test)]
#[path = "channel_directory/edit_test.rs"]
mod edit_test;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum Page {
    #[default]
    Closed,
    Browse,
    Create,
    Members,
    Info,
    Add,
    People,
}

pub(crate) enum Action {
    Show(Page),
    Search(String),
    More,
    Create(String, String, bool),
    Open(String),
    TogglePeer(String),
    Start,
    Add(String),
    Remove(String),
    Admin(String, bool),
    Leave,
    SetMuted(String, bool),
    EditInfo(String),
    CancelEditInfo(String),
    RetryEditInfo(String),
    SaveInfo(String, u64, ChannelText),
}

#[derive(Clone, Debug)]
pub(super) struct Scope {
    epoch: u64,
    intent: u64,
    selection: Selection,
    membership: Option<u64>,
    membership_add: Option<MembershipAddStamp>,
}

impl Scope {
    fn same_route(&self, other: &Self) -> bool {
        self.epoch == other.epoch
            && self.intent == other.intent
            && self.selection == other.selection
    }

    fn same_access(&self, other: &Self) -> bool {
        self.same_route(other) && self.membership == other.membership
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ChannelInfo {
    pub name: String,
    pub header: String,
    pub purpose: String,
    pub visibility: ChannelVisibility,
    pub muted: Option<bool>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum InfoEdit {
    #[default]
    Closed,
    Editing,
    Checking,
    Conflict,
    Saved,
    Unavailable,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Panel {
    pub page: Page,
    pub title: String,
    pub info: Option<ChannelInfo>,
    pub info_edit: InfoEdit,
    pub info_edit_id: Option<u64>,
    pub info_save_revision: Option<u64>,
    pub rooms: Vec<Room>,
    pub people: Vec<Me>,
    pub members: Vec<RosterMember>,
    pub peers: Vec<Me>,
    pub can_leave: bool,
    pub permissions: ChannelMemberPermissions,
    pub more: bool,
    pub loading: bool,
    pub saving: bool,
    pub error: String,
    pub notice: String,
}

struct InfoEditor {
    // The ID survives a same-route recheck, while each read changes the
    // revision required to authorize Save.
    id: u64,
    original: ChannelText,
    conflict: bool,
}

#[derive(Default)]
pub(super) struct State {
    pub(super) view: Panel,
    scope: Option<Scope>,
    read: Option<AbortHandle>,
    write: bool,
    recheck_mute: bool,
    info_editor: Option<InfoEditor>,
    pub(super) membership_rechecks: HashMap<String, MembershipRecheck>,
    membership_recheck_revision: u64,
    membership_add_checks: HashMap<(Option<String>, String), Arc<()>>,
    membership_add_for_unknown_room: Arc<()>,
    revision: u64,
    query: String,
    page: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum MembershipRecheck {
    Pending(u64),
    Rejoining {
        revision: u64,
        retried: bool,
    },
    Verified,
    Rejected,
    Retry {
        after_directory: u64,
        not_before: Instant,
        rejoin: bool,
    },
}

#[derive(Clone, Copy)]
enum MembershipProbe {
    StaleDenial,
    Rejoin,
    RejoinRetry,
}

// The controller owns the strong reference until an add for the exact route.
// Each pending check can then tell that it started before the add.
#[derive(Clone, Debug)]
pub(super) struct MembershipAddStamp(Weak<()>);

impl MembershipAddStamp {
    pub(super) fn is_current(&self) -> bool {
        self.0.upgrade().is_some()
    }
}

impl State {
    fn close(&mut self) {
        if let Some(read) = self.read.take() {
            read.abort();
        }
        self.revision = self.revision.wrapping_add(1);
        self.view = Panel::default();
        self.scope = None;
        self.recheck_mute = false;
        self.info_editor = None;
        self.query.clear();
        self.page = 0;
    }

    fn accepts(&self, scope: &Scope, revision: u64) -> bool {
        self.scope
            .as_ref()
            .is_some_and(|active| active.same_access(scope))
            && self.revision == revision
    }
}

pub(super) enum Completion {
    Read(Scope, u64, usize, Result<Results>),
    Write(Scope, u64, Result<Change>),
    Edit(Scope, u64, Result<ChannelEdit>),
    MembershipRechecked {
        epoch: u64,
        revision: u64,
        room: String,
        result: Result<()>,
    },
}

pub(super) enum Results {
    Rooms(Vec<Room>, bool),
    Members(Vec<RosterMember>, bool, Result<ChannelMemberPermissions>),
    Candidates(Vec<Me>, ChannelMemberPermissions),
    People(Vec<Me>),
    Info(Option<ChannelInfo>),
}

pub(super) enum Change {
    Open(Room),
    Left(String),
    Members(String, String),
    Muted(Option<bool>),
}

impl Controller {
    fn channel_scope(&self, page: Page) -> Scope {
        Scope {
            epoch: self.epoch,
            intent: self.intent,
            selection: self.workspace.selection.clone(),
            membership: (page == Page::Info).then_some(self.membership_revision),
            membership_add: None,
        }
    }

    fn channel_panel_is_current(&self) -> bool {
        let page = self.channels.view.page;
        self.channels
            .scope
            .as_ref()
            .is_some_and(|scope| scope.same_access(&self.channel_scope(page)))
            && (page != Page::Info || navigation_is_current(&self.navigation, self.intent))
    }

    fn channel_completion_is_current(&self, scope: &Scope, revision: u64) -> bool {
        self.channels.accepts(scope, revision)
            && self.channel_panel_is_current()
            && navigation_is_current(&self.navigation, scope.intent)
    }

    pub(super) fn close_channel_panel_if_moved(&mut self) {
        if let Some(scope) = &self.channels.scope
            && !self.channel_panel_is_current()
        {
            if self.channels.info_editor.is_some()
                && navigation_is_current(&self.navigation, self.intent)
                && scope.same_route(&self.channel_scope(Page::Info))
            {
                let editor = self.channels.info_editor.take();
                // The regular Info read verifies the exact channel's
                // membership and content access. Publish neither its previous
                // metadata nor an editable form until the new result arrives.
                self.show_channel_page(Page::Info);
                if self.channels.view.page == Page::Info {
                    self.channels.info_editor = editor;
                    self.channels.view.info_edit = InfoEdit::Checking;
                }
            } else if self.channels.recheck_mute
                && self.live_online
                && navigation_is_current(&self.navigation, self.intent)
                && scope.same_route(&self.channel_scope(Page::Info))
            {
                // The server emits channel_member_updated for notify_props, which
                // shares the access revision with role changes. Re-read instead
                // of retaining private details from the old revision.
                self.show_channel_page(Page::Info);
                self.channels.recheck_mute = self.channels.view.page == Page::Info;
            } else {
                self.channels.close();
            }
        }
    }

    pub(super) fn channel_panel(&self) -> Panel {
        if self.channel_panel_is_current() {
            let mut panel = self.channels.view.clone();
            if let Some(editor) = &self.channels.info_editor {
                panel.info_edit_id = Some(editor.id);
                if panel.info_edit == InfoEdit::Editing {
                    panel.info_save_revision = Some(self.channels.revision);
                }
            }
            panel
        } else {
            Panel::default()
        }
    }

    pub(super) fn channel_action(&mut self, epoch: u64, intent: u64, action: Action) {
        if !self.current(epoch)
            || intent != self.intent
            || !navigation_is_current(&self.navigation, intent)
        {
            return;
        }
        let panel = &self.channels.view;
        match action {
            Action::Show(Page::Add)
                if panel.page != Page::Members
                    || !self.channel_panel_is_current()
                    || !panel.permissions.manage_members => {}
            Action::Show(page) => self.show_channel_page(page),
            _ if !self.channel_panel_is_current() => {}
            Action::Search(query) if panel.page != Page::Info && !self.channels.write => {
                self.channels.query = query.trim().to_owned();
                self.channels.page = 0;
                self.channels.view.rooms.clear();
                self.channels.view.people.clear();
                self.channels.view.members.clear();
                self.channels.view.more = false;
                self.channels.view.notice.clear();
                self.load_channel_page(0);
            }
            Action::More if panel.more && !panel.loading && !panel.saving => {
                self.load_channel_page(self.channels.page + 1);
            }
            Action::TogglePeer(id) if panel.page == Page::People && !panel.saving => {
                let panel = &mut self.channels.view;
                if let Some(index) = panel.peers.iter().position(|person| person.id == id) {
                    panel.peers.remove(index);
                } else if panel.peers.len() < 7
                    && let Some(person) = panel.people.iter().find(|person| person.id == id)
                {
                    panel.peers.push(person.clone());
                }
            }
            Action::CancelEditInfo(id)
                if panel.info_edit == InfoEdit::Checking
                    && self.workspace.selection.room.as_deref() == Some(id.as_str()) =>
            {
                self.show_channel_page(Page::Info);
            }
            _ if panel.saving || panel.loading || self.channels.write => {}
            action => self.change_channel(action),
        }
    }

    fn show_channel_page(&mut self, page: Page) {
        self.channels.close();
        if page == Page::Closed {
            return;
        }
        let scope = self.channel_scope(page);
        let team = &scope.selection.team;
        let room = scope
            .selection
            .room
            .as_ref()
            .and_then(|id| self.workspace.rooms.iter().find(|room| &room.id == id));
        let team_name = self
            .workspace
            .teams
            .iter()
            .find(|candidate| &candidate.id == team)
            .map(|candidate| candidate.name.clone());
        let (title, can_leave) = match page {
            Page::Closed => return,
            Page::Browse | Page::Create => match team_name {
                Some(name) => (name, false),
                None => return,
            },
            Page::People => (String::new(), false),
            Page::Info => match room {
                Some(room)
                    if !room.direct
                        && &room.team_id == team
                        && !self.denied.contains_key(&room.id) =>
                {
                    (String::new(), false)
                }
                _ => return,
            },
            Page::Members | Page::Add => match room {
                Some(room) if page == Page::Members || !room.direct => {
                    (room.name.clone(), !room.direct)
                }
                _ => return,
            },
        };
        self.channels.scope = Some(scope);
        self.channels.view = Panel {
            page,
            title,
            can_leave,
            saving: self.channels.write,
            ..Panel::default()
        };
        if matches!(page, Page::Browse | Page::Members | Page::Add | Page::Info) {
            self.load_channel_page(0);
        }
    }

    fn load_channel_page(&mut self, page: usize) {
        let Some((client, mut scope)) = self.client.clone().zip(self.channels.scope.clone()) else {
            return;
        };
        let mode = self.channels.view.page;
        if matches!(mode, Page::Closed | Page::Create) {
            return;
        }
        if let Some(read) = self.channels.read.take() {
            read.abort();
        }
        self.channels.revision = self.channels.revision.wrapping_add(1);
        let team_channel = self.channels.view.can_leave;
        self.channels.view.loading = true;
        self.channels.view.permissions = ChannelMemberPermissions::default();
        self.channels.view.error.clear();
        let revision = self.channels.revision;
        let term = self.channels.query.clone();
        self.stamp_scope_membership_add(&mut scope);
        self.channels.read = Some(self.jobs.spawn(async move {
            let result =
                read_page(&client, &scope.selection, mode, team_channel, &term, page).await;
            Job::Channel(Completion::Read(scope, revision, page, result))
        }));
    }

    fn change_channel(&mut self, action: Action) {
        let Some((client, mut scope)) = self.client.clone().zip(self.channels.scope.clone()) else {
            return;
        };
        let panel = &self.channels.view;
        let room = scope.selection.room.clone().unwrap_or_default();
        let write = match action {
            Action::Open(id) if panel.page == Page::Browse => {
                if self.workspace.rooms.iter().any(|room| room.id == id)
                    && panel.rooms.iter().any(|room| room.id == id)
                {
                    self.channels.close();
                    self.select_room(id);
                    return;
                }
                let Some(room) = panel.rooms.iter().find(|room| room.id == id) else {
                    return;
                };
                Write::Join(room.clone())
            }
            Action::Create(display, address, private) if panel.page == Page::Create => {
                let name = if address.trim().is_empty() {
                    channel_name(&display)
                } else {
                    address
                };
                let visibility = if private {
                    ChannelVisibility::Private
                } else {
                    ChannelVisibility::Public
                };
                Write::Create(display, name, visibility)
            }
            Action::Start if panel.page == Page::People && !panel.peers.is_empty() => {
                Write::Conversation(panel.peers.iter().map(|peer| peer.id.clone()).collect())
            }
            Action::Leave if panel.page == Page::Members && panel.can_leave => Write::Leave(room),
            Action::EditInfo(id)
                if panel.page == Page::Info
                    && self.channels.info_editor.is_none()
                    && id == room =>
            {
                let Some(info) = &panel.info else { return };
                self.channels.revision = self.channels.revision.wrapping_add(1);
                self.channels.info_editor = Some(InfoEditor {
                    id: self.channels.revision,
                    original: ChannelText {
                        header: info.header.clone(),
                        purpose: info.purpose.clone(),
                    },
                    conflict: false,
                });
                self.channels.view.info_edit = InfoEdit::Editing;
                self.channels.view.error.clear();
                return;
            }
            Action::CancelEditInfo(id)
                if panel.page == Page::Info && panel.info.is_some() && id == room =>
            {
                if panel.info_edit == InfoEdit::Conflict {
                    self.show_channel_page(Page::Info);
                } else {
                    self.channels.info_editor = None;
                    self.channels.view.info_edit = InfoEdit::Closed;
                    self.channels.view.error.clear();
                }
                return;
            }
            Action::RetryEditInfo(id) if panel.info_edit == InfoEdit::Checking && id == room => {
                self.load_channel_page(0);
                return;
            }
            Action::SaveInfo(id, revision, text)
                if panel.page == Page::Info
                    && panel.info_edit == InfoEdit::Editing
                    && revision == self.channels.revision
                    && id == room
                    && !self.denied.contains_key(&room) =>
            {
                let Some(editor) = &self.channels.info_editor else {
                    return;
                };
                let original = editor.original.clone();
                self.stamp_scope_membership_add(&mut scope);
                self.channels.write = true;
                self.channels.view.saving = true;
                self.channels.view.error.clear();
                let revision = self.channels.revision;
                self.jobs.spawn(async move {
                    let result = client
                        .check_channel_edit(&scope.selection.team, &room, &original, text)
                        .await;
                    Job::Channel(Completion::Edit(scope, revision, result))
                });
                return;
            }
            Action::SetMuted(id, muted)
                if panel.page == Page::Info
                    && !room.is_empty()
                    && !matches!(panel.info_edit, InfoEdit::Editing | InfoEdit::Conflict)
                    && id == room
                    && panel.info.as_ref().and_then(|info| info.muted) == Some(!muted) =>
            {
                self.channels.recheck_mute = true;
                Write::SetMuted(room, muted)
            }
            Action::Add(id) if panel.page == Page::Add && panel.permissions.manage_members => {
                let Some(person) = panel.people.iter().find(|person| person.id == id) else {
                    return;
                };
                Write::Member(room, person.clone(), MemberChange::Add)
            }
            Action::Remove(ref id) | Action::Admin(ref id, _)
                if panel.page == Page::Members && id != &client.me().id =>
            {
                let Some(member) = panel.members.iter().find(|member| &member.user.id == id) else {
                    return;
                };
                let change = match action {
                    Action::Remove(_) if panel.permissions.can_remove(member) => {
                        MemberChange::Remove
                    }
                    Action::Admin(_, admin)
                        if panel.permissions.manage_roles
                            && !member.guest
                            && member.admin != admin =>
                    {
                        MemberChange::Admin(admin)
                    }
                    _ => return,
                };
                Write::Member(room, member.user.clone(), change)
            }
            _ => return,
        };
        self.channels.write = true;
        self.channels.view.saving = true;
        self.channels.view.error.clear();
        self.channels.view.notice.clear();
        let revision = self.channels.revision;
        self.stamp_scope_membership_add(&mut scope);
        self.jobs.spawn(async move {
            let result = write.apply(&client, &scope.selection.team).await;
            Job::Channel(Completion::Write(scope, revision, result))
        });
    }

    pub(super) fn complete_channel(&mut self, job: Completion) {
        let (scope, revision) = match &job {
            Completion::Read(scope, revision, ..)
            | Completion::Write(scope, revision, ..)
            | Completion::Edit(scope, revision, ..) => (scope, *revision),
            Completion::MembershipRechecked {
                epoch,
                revision,
                room,
                result,
            } => {
                let pending = self.channels.membership_rechecks.get(room).copied();
                if self.current(*epoch)
                    && matches!(
                        pending,
                        Some(MembershipRecheck::Pending(active)
                            | MembershipRecheck::Rejoining { revision: active, .. })
                            if active == *revision
                    )
                {
                    self.channels.membership_rechecks.remove(room);
                    match result {
                        Ok(()) if self.denied.contains_key(room) => {
                            // Keep the denial visible until a fresh directory
                            // can install rows under this proof.
                            self.channels
                                .membership_rechecks
                                .insert(room.clone(), MembershipRecheck::Verified);
                            self.invalidate_directory();
                        }
                        Err(error) if error.is_unauthorized() => self.expired(),
                        Err(error)
                            if self.denied.contains_key(room)
                                && !matches!(
                                    pending,
                                    Some(MembershipRecheck::Rejoining { retried: true, .. })
                                )
                                && membership_recheck_is_transient(*error) =>
                        {
                            // Leave the room hidden. Only a later successful
                            // directory cycle can schedule another exact probe.
                            self.channels.membership_rechecks.insert(
                                room.clone(),
                                MembershipRecheck::Retry {
                                    after_directory: self.directory_id,
                                    not_before: Instant::now() + DIRECTORY_REFRESH,
                                    rejoin: matches!(
                                        pending,
                                        Some(MembershipRecheck::Rejoining { .. })
                                    ),
                                },
                            );
                        }
                        _ if self.denied.contains_key(room) => {
                            self.channels
                                .membership_rechecks
                                .insert(room.clone(), MembershipRecheck::Rejected);
                            // A directory that overlapped the probe cannot
                            // lift the denial after the probe has settled.
                            if self.directory_job.is_some() {
                                self.invalidate_directory();
                            }
                        }
                        _ => {}
                    }
                }
                return;
            }
        };
        if !self.current(scope.epoch) {
            return;
        }
        // This proof names one room. The account-wide revision may have
        // advanced because a different room changed. Hide this room first;
        // resolve any ambiguity with a fresh read independent of the pane.
        if matches!(
            &job,
            Completion::Read(_, _, _, Ok(Results::Info(None)))
                | Completion::Write(_, _, Ok(Change::Muted(None)))
                | Completion::Edit(_, _, Ok(ChannelEdit::MembershipMissing))
        ) && let Some(room) = scope.selection.room.as_deref()
        {
            if matches!(&job, Completion::Write(..) | Completion::Edit(..)) {
                self.channels.write = false;
                self.channels.view.saving = false;
            }
            self.reject_room_membership_with_stamp(
                room,
                &scope.selection.team,
                scope.membership,
                scope.membership_add.as_ref(),
            );
            return;
        }
        let current = self.channel_completion_is_current(scope, revision);
        match job {
            Completion::Read(_, _, page, result) if current => {
                self.channels.read = None;
                self.channels.view.loading = false;
                match result {
                    Ok(result) => self.install_channel_page(page, result),
                    Err(error) if error.is_unauthorized() => self.expired(),
                    Err(error) => {
                        let panel = &mut self.channels.view;
                        if matches!(error.status(), Some(403 | 404)) {
                            panel.rooms.clear();
                            panel.people.clear();
                            panel.members.clear();
                            panel.more = false;
                        }
                        if panel.info_edit == InfoEdit::Checking
                            && !membership_recheck_is_transient(error)
                        {
                            // An invalid or denied read cannot vouch for the
                            // hidden editor, even if metadata was returned.
                            self.channels.info_editor = None;
                            panel.info_edit = InfoEdit::Unavailable;
                        }
                        panel.error = error.to_string();
                    }
                }
            }
            Completion::Edit(mut scope, revision, result) => {
                self.channels.write = false;
                self.channels.view.saving = false;
                match result {
                    Ok(ChannelEdit::Ready(edit)) if current => {
                        if let Some(client) = self.client.clone() {
                            self.stamp_scope_membership_add(&mut scope);
                            self.channels.write = true;
                            self.channels.view.saving = true;
                            self.jobs.spawn(async move {
                                let result = client.confirm_channel_edit(edit).await;
                                Job::Channel(Completion::Edit(scope, revision, result))
                            });
                        }
                    }
                    Err(error) if error.is_unauthorized() => self.expired(),
                    Ok(ChannelEdit::Saved(text)) if current => {
                        self.channels.info_editor = None;
                        if let Some(info) = &mut self.channels.view.info {
                            info.header = text.header;
                            info.purpose = text.purpose;
                            self.channels.view.info_edit = InfoEdit::Saved;
                        }
                    }
                    Ok(ChannelEdit::Conflict) if current => {
                        if let Some(editor) = &mut self.channels.info_editor {
                            editor.conflict = true;
                        }
                        self.channels.view.info_edit = InfoEdit::Conflict;
                    }
                    Ok(ChannelEdit::Unavailable) if current => {
                        self.channels.info_editor = None;
                        self.channels.view.info = None;
                        self.channels.view.info_edit = InfoEdit::Unavailable;
                    }
                    Err(error) if current => {
                        self.channels.view.error = error.to_string();
                    }
                    _ => {}
                }
            }
            Completion::Write(scope, _, result) => {
                self.channels.write = false;
                self.channels.view.saving = false;
                let mute = scope.membership.is_some();
                if mute
                    && !current
                    && self.channels.recheck_mute
                    && self.channel_panel_is_current()
                    && scope.same_route(&self.channel_scope(Page::Info))
                {
                    // A membership event may have started a fresh read before
                    // the PUT settled. Confirm again under the new scope.
                    self.channels.view.info = None;
                    self.load_channel_page(0);
                }
                match result {
                    Ok(change) => {
                        self.install_channel_change(change, current, &scope.selection.team)
                    }
                    Err(error) if error.is_unauthorized() => self.expired(),
                    Err(error) => {
                        if current {
                            self.channels.view.error = error.to_string();
                            if mute {
                                if matches!(error.status(), Some(403 | 404)) {
                                    self.channels.view.info = None;
                                } else if let Some(info) = &mut self.channels.view.info {
                                    info.muted = None;
                                }
                            }
                        }
                        // A lost response may still have changed membership on the server.
                        self.directory_dirty = true;
                    }
                }
            }
            _ => {}
        }
    }

    fn install_channel_page(&mut self, page: usize, result: Results) {
        if let Results::Members(_, _, Err(error)) = &result
            && error.is_unauthorized()
        {
            self.expired();
            return;
        }
        self.channels.page = page;
        let panel = &mut self.channels.view;
        match result {
            Results::Rooms(rooms, more) => {
                append_unique(&mut panel.rooms, rooms, |room| &room.id);
                panel.more = more;
            }
            Results::Members(members, more, permissions) => {
                append_unique(&mut panel.members, members, |member| &member.user.id);
                panel.more = more;
                match permissions {
                    Ok(permissions) => panel.permissions = permissions,
                    Err(error) => {
                        panel.error = format!("Could not check channel permissions. {error}")
                    }
                }
            }
            Results::Candidates(people, permissions) => {
                panel.people = people;
                panel.permissions = permissions;
                if !permissions.manage_members {
                    panel.error = "Mattermost did not grant permission to add members.".into();
                }
            }
            Results::People(people) => {
                panel.people = people;
                panel.more = false;
            }
            Results::Info(info) => {
                if let (Some(editor), Some(info)) = (&mut self.channels.info_editor, &info) {
                    editor.conflict |= editor.original.header != info.header
                        || editor.original.purpose != info.purpose;
                    panel.info_edit = if editor.conflict {
                        InfoEdit::Conflict
                    } else {
                        InfoEdit::Editing
                    };
                }
                panel.info = info;
            }
        }
    }

    fn install_channel_change(&mut self, change: Change, current: bool, origin_team: &str) {
        match change {
            Change::Open(room) if current => {
                let id = room.id.clone();
                self.allow_room(&id);
                self.workspace.known_rooms.insert(id.clone());
                if !self.workspace.rooms.iter().any(|entry| entry.id == id) {
                    self.workspace.rooms.push(room);
                }
                self.channels.close();
                self.select_room(id);
            }
            Change::Left(id) => {
                if current {
                    self.channels.close();
                }
                self.revoke_directory_room(&id, origin_team);
            }
            Change::Muted(Some(muted)) => {
                if current && let Some(info) = &mut self.channels.view.info {
                    info.muted = Some(muted);
                }
                self.invalidate_directory();
                return;
            }
            Change::Muted(None) => return,
            Change::Members(room, notice)
                if matches!(self.channels.view.page, Page::Members | Page::Add)
                    && self.workspace.selection.room.as_deref() == Some(&room)
                    && self.channel_panel_is_current() =>
            {
                self.channels.view.members.clear();
                self.channels.view.people.clear();
                self.channels.view.more = false;
                if current {
                    self.channels.view.notice = notice;
                }
                self.load_channel_page(0);
                return;
            }
            Change::Members(..) => return,
            Change::Open(_) => {}
        }
        if let Some(job) = self.directory_job.take() {
            job.abort();
        }
        self.refresh_directory();
    }

    pub(super) fn reject_room_membership(&mut self, room: &str, team: &str, revision: Option<u64>) {
        let probe =
            (revision != Some(self.membership_revision)).then_some(MembershipProbe::StaleDenial);
        self.apply_membership_rejection(room, team, probe);
    }

    pub(super) fn reject_room_membership_with_stamp(
        &mut self,
        room: &str,
        team: &str,
        revision: Option<u64>,
        stamp: Option<&MembershipAddStamp>,
    ) {
        if stamp.is_some_and(|stamp| stamp.0.upgrade().is_none()) {
            self.apply_membership_rejection(room, team, Some(MembershipProbe::Rejoin));
        } else {
            self.reject_room_membership(room, team, revision);
        }
    }

    fn apply_membership_rejection(
        &mut self,
        room: &str,
        team: &str,
        probe: Option<MembershipProbe>,
    ) {
        self.revoke_directory_room(room, team);
        self.invalidate_directory();
        if let Some(probe) = probe {
            self.start_membership_recheck(room.to_owned(), probe);
        }
    }

    pub(super) fn membership_add_stamp(&mut self, team: &str, room: &str) -> MembershipAddStamp {
        self.track_membership_add(Some(team), room)
    }

    /// Retained drafts can identify a room without knowing its current team.
    pub(super) fn membership_add_stamp_for_room(&mut self, room: &str) -> MembershipAddStamp {
        self.track_membership_add(None, room)
    }

    pub(super) fn membership_add_stamp_for_unknown_room(&self) -> MembershipAddStamp {
        MembershipAddStamp(Arc::downgrade(
            &self.channels.membership_add_for_unknown_room,
        ))
    }

    fn track_membership_add(&mut self, team: Option<&str>, room: &str) -> MembershipAddStamp {
        let checks = &mut self.channels.membership_add_checks;
        // Keep entries only while a request or a queued completion holds a stamp.
        checks.retain(|_, token| Arc::weak_count(token) != 0);
        MembershipAddStamp(Arc::downgrade(
            checks
                .entry((team.map(str::to_owned), room.to_owned()))
                .or_default(),
        ))
    }

    fn stamp_scope_membership_add(&mut self, scope: &mut Scope) {
        if scope.membership.is_some()
            && let Some(room) = &scope.selection.room
        {
            scope.membership_add = Some(self.membership_add_stamp(&scope.selection.team, room));
        }
    }

    pub(super) fn recheck_rejoined_room(&mut self, room: String, team: &str) {
        // A post link does not know its room until the lookup returns.
        // An overlapping add requires a fresh proof for the reported room.
        Arc::make_mut(&mut self.channels.membership_add_for_unknown_room);
        let checks = &mut self.channels.membership_add_checks;
        checks.remove(&(Some(team.to_owned()), room.clone()));
        checks.remove(&(None, room.clone()));
        if self
            .denied
            .get(&room)
            .is_some_and(|origin| origin == team || origin.is_empty())
        {
            // A probe started before the add can still return an old denial.
            // Replace its revision with one issued after the add.
            if !matches!(
                self.channels.membership_rechecks.get(&room),
                Some(
                    MembershipRecheck::Rejoining { .. }
                        | MembershipRecheck::Retry { rejoin: true, .. }
                        | MembershipRecheck::Verified
                )
            ) {
                self.start_membership_recheck(room, MembershipProbe::Rejoin);
            }
        }
    }

    fn revoke_directory_room(&mut self, room: &str, origin_team: &str) {
        // The controller may already have moved on to a different directory.
        self.revoke_room_with_team(room, Some(origin_team));
    }

    pub(super) fn apply_directory_membership(&mut self, team: &str, rooms: &[Room]) {
        if self.denied.is_empty() {
            return;
        }
        let now = Instant::now();
        let mut retries = Vec::new();
        Arc::make_mut(&mut self.denied).retain(|room, denied_team| {
            let contains_room = || {
                rooms.iter().any(|row| {
                    &row.id == room
                        && (row.team_id == team || (row.direct && row.team_id.is_empty()))
                })
            };
            if denied_team.is_empty() {
                // A global result can identify a room without identifying its team.
                // No other directory's omission may release that denial.
                if !contains_room() {
                    return true;
                }
                *denied_team = team.to_owned();
            } else if denied_team != team {
                return true;
            }
            match self.channels.membership_rechecks.get(room) {
                Some(MembershipRecheck::Verified) if contains_room() => {
                    self.channels.membership_rechecks.remove(room);
                    false
                }
                Some(
                    MembershipRecheck::Pending(_)
                    | MembershipRecheck::Rejoining { .. }
                    | MembershipRecheck::Verified
                    | MembershipRecheck::Rejected,
                ) => true,
                Some(MembershipRecheck::Retry {
                    after_directory,
                    not_before,
                    rejoin,
                }) => {
                    if self.directory_id != *after_directory
                        && now >= *not_before
                        && rooms
                            .iter()
                            .any(|candidate| &candidate.id == room && candidate.team_id == team)
                    {
                        let probe = if *rejoin {
                            MembershipProbe::RejoinRetry
                        } else {
                            MembershipProbe::StaleDenial
                        };
                        retries.push((room.clone(), probe));
                    }
                    true
                }
                None => rooms.iter().any(|candidate| &candidate.id == room),
            }
        });
        for (room, probe) in retries {
            self.start_membership_recheck(room, probe);
        }
    }

    fn start_membership_recheck(&mut self, room: String, probe: MembershipProbe) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let epoch = self.epoch;
        let revision = self.channels.membership_recheck_revision.wrapping_add(1);
        self.channels.membership_recheck_revision = revision;
        let pending = match probe {
            MembershipProbe::StaleDenial => MembershipRecheck::Pending(revision),
            MembershipProbe::Rejoin | MembershipProbe::RejoinRetry => {
                MembershipRecheck::Rejoining {
                    revision,
                    retried: matches!(probe, MembershipProbe::RejoinRetry),
                }
            }
        };
        self.channels
            .membership_rechecks
            .insert(room.clone(), pending);
        self.jobs.spawn(async move {
            // This helper reads the authenticated user's exact membership and
            // bypasses cached HTTP responses.
            let result = client.require_membership(&room).await;
            Job::Channel(Completion::MembershipRechecked {
                epoch,
                revision,
                room,
                result,
            })
        });
    }
}

fn membership_recheck_is_transient(error: Error) -> bool {
    error == Error::Transport || matches!(error.status(), Some(408 | 429 | 500..=599))
}

async fn read_page(
    client: &Client,
    selection: &Selection,
    mode: Page,
    team_channel: bool,
    term: &str,
    page: usize,
) -> Result<Results> {
    let channel = selection.room.as_deref().unwrap_or_default();
    Ok(match mode {
        Page::Browse => {
            let page = client.public_channels(&selection.team, term, page).await?;
            Results::Rooms(page.rooms, page.more)
        }
        Page::Members => {
            let permissions = async {
                if team_channel {
                    client
                        .channel_member_permissions(&selection.team, channel)
                        .await
                } else {
                    Ok(ChannelMemberPermissions::default())
                }
            };
            let (roster, permissions) =
                tokio::join!(client.channel_roster(channel, term, page), permissions);
            let roster = roster?;
            Results::Members(roster.members, roster.more, permissions)
        }
        Page::Add => {
            let permissions = client
                .channel_member_permissions(&selection.team, channel)
                .await?;
            let people = if permissions.manage_members {
                client
                    .search_people(term, Some(&selection.team), Some(channel))
                    .await?
            } else {
                Vec::new()
            };
            Results::Candidates(people, permissions)
        }
        Page::People => Results::People(client.search_people(term, None, None).await?),
        Page::Info => Results::Info(client.channel_info(&selection.team, channel).await?.map(
            |(name, header, purpose, visibility, muted)| ChannelInfo {
                name,
                header,
                purpose,
                visibility,
                muted,
            },
        )),
        _ => return Err(Error::InvalidInput("Select a directory to search.")),
    })
}

enum Write {
    Join(Room),
    Create(String, String, ChannelVisibility),
    Conversation(Vec<String>),
    Leave(String),
    SetMuted(String, bool),
    Member(String, Me, MemberChange),
}

enum MemberChange {
    Add,
    Remove,
    Admin(bool),
}

impl Write {
    async fn apply(self, client: &Client, team: &str) -> Result<Change> {
        Ok(match self {
            Self::SetMuted(room, muted) => {
                Change::Muted(client.set_channel_muted(&room, muted).await?)
            }
            Self::Join(room) => {
                client.add_channel_member(&room.id, &client.me().id).await?;
                Change::Open(room)
            }
            Self::Create(display, name, visibility) => Change::Open(
                client
                    .create_channel(team, &display, &name, visibility)
                    .await?,
            ),
            Self::Conversation(peers) => Change::Open(client.create_conversation(&peers).await?),
            Self::Leave(room) => {
                client.remove_channel_member(&room, &client.me().id).await?;
                Change::Left(room)
            }
            Self::Member(room, user, change) => {
                let message = match change {
                    MemberChange::Add => {
                        client.add_channel_member(&room, &user.id).await?;
                        format!("Added @{}.", user.username)
                    }
                    MemberChange::Remove => {
                        client.remove_channel_member(&room, &user.id).await?;
                        format!("Removed @{}.", user.username)
                    }
                    MemberChange::Admin(admin) => {
                        client.set_channel_admin(&room, &user.id, admin).await?;
                        format!("Updated the role of @{}.", user.username)
                    }
                };
                Change::Members(room, message)
            }
        })
    }
}

fn channel_name(display: &str) -> String {
    let mut name = String::new();
    for word in display
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
    {
        if !name.is_empty() {
            name.push('-');
        }
        name.push_str(&word.to_ascii_lowercase());
        if name.len() >= 64 {
            name.truncate(64);
            break;
        }
    }
    name.trim_end_matches('-').to_owned()
}

fn append_unique<T>(rows: &mut Vec<T>, next: Vec<T>, id: impl Fn(&T) -> &str) {
    let mut seen: std::collections::HashSet<String> =
        rows.iter().map(|row| id(row).to_owned()).collect();
    rows.extend(
        next.into_iter()
            .filter(|row| seen.insert(id(row).to_owned())),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn membership_add_stamps_follow_pending_checks_for_the_exact_route() {
        let mut controller = Controller::default();
        let original = controller.membership_add_stamp("alpha", "private");
        let second = controller.membership_add_stamp("alpha", "private");
        let other_team = controller.membership_add_stamp("beta", "private");
        controller.recheck_rejoined_room("private".into(), "alpha");
        assert!(original.0.upgrade().is_none());
        assert!(second.0.upgrade().is_none());
        assert!(other_team.0.upgrade().is_some());

        let fresh = controller.membership_add_stamp("alpha", "private");
        assert!(fresh.0.upgrade().is_some());
        assert!(original.0.upgrade().is_none());
        drop(other_team);
        drop(fresh);
        let _next = controller.membership_add_stamp("alpha", "neighbor");
        assert_eq!(controller.channels.membership_add_checks.len(), 1);
    }

    #[test]
    fn membership_retry_is_limited_to_transient_failures() {
        assert!(membership_recheck_is_transient(Error::Transport));
        assert!(!membership_recheck_is_transient(Error::InvalidResponse));
        for code in [401_u16, 403, 404, 408, 429, 500, 503] {
            assert_eq!(
                membership_recheck_is_transient(Error::Http(code.try_into().unwrap())),
                matches!(code, 408 | 429 | 500 | 503)
            );
        }
    }

    #[test]
    fn a_prior_read_is_rejected_after_a_new_search_or_reopening_a_panel() {
        let scope = Scope {
            epoch: 1,
            intent: 2,
            membership: None,
            membership_add: None,
            selection: Selection {
                team: "alpha".into(),
                room: Some("room".into()),
                ..Selection::default()
            },
        };
        let mut state = State {
            scope: Some(scope.clone()),
            ..State::default()
        };
        let first = state.revision;
        assert!(state.accepts(&scope, first));
        state.revision += 1;
        assert!(!state.accepts(&scope, first));
        let second = state.revision;
        state.close();
        state.scope = Some(scope.clone());
        assert!(!state.accepts(&scope, second));
        assert!(state.accepts(&scope, state.revision));
    }

    #[test]
    fn a_panel_is_hidden_after_navigation_to_another_team_or_back_to_the_original() {
        let mut controller = Controller::default();
        let original = Selection {
            team: "alpha".into(),
            room: Some("room".into()),
            ..Selection::default()
        };
        controller.workspace.selection = original.clone();
        controller.channels.scope = Some(controller.channel_scope(Page::Members));
        controller.channels.view.page = Page::Members;
        assert_eq!(controller.channel_panel().page, Page::Members);

        controller.intent += 1;
        controller.workspace.selection.team = "beta".into();
        assert_eq!(controller.channel_panel().page, Page::Closed);

        controller.intent += 1;
        controller.workspace.selection = original;
        assert_eq!(controller.channel_panel().page, Page::Closed);
    }

    #[test]
    fn channel_info_is_hidden_and_its_result_rejected_after_access_or_context_changes() {
        use std::sync::atomic::Ordering;

        let mut controller = Controller::default();
        controller.workspace.selection.team = "team".into();
        controller.workspace.selection.room = Some("room".into());
        let scope = controller.channel_scope(Page::Info);
        let info = ChannelInfo {
            name: "Channel".into(),
            header: "Private header".into(),
            purpose: "Private description".into(),
            visibility: ChannelVisibility::Private,
            muted: None,
        };
        controller.channels.scope = Some(scope.clone());
        controller.channels.view.page = Page::Info;
        controller.install_channel_page(0, Results::Info(Some(info.clone())));
        let revision = controller.channels.revision;
        assert!(controller.channel_completion_is_current(&scope, revision));
        assert_eq!(controller.channel_panel().info, Some(info));

        let assert_hidden = |controller: &Controller| {
            assert!(!controller.channel_completion_is_current(&scope, revision));
            assert_eq!(controller.channel_panel(), Panel::default());
        };
        controller.epoch += 1;
        assert_hidden(&controller);
        controller.epoch -= 1;
        controller.workspace.selection.team = "other-team".into();
        assert_hidden(&controller);
        controller.workspace.selection.team = "team".into();
        controller.workspace.selection.room = Some("other-room".into());
        assert_hidden(&controller);
        controller.workspace.selection.room = Some("room".into());
        controller
            .navigation
            .store(controller.intent + 1, Ordering::Release);
        assert_hidden(&controller);
        controller
            .navigation
            .store(controller.intent, Ordering::Release);
        controller.membership_revision += 1;
        assert_hidden(&controller);
        controller.close_channel_panel_if_moved();
        assert_eq!(controller.channels.view, Panel::default());
        controller.channels.scope = Some(controller.channel_scope(Page::Info));
        controller.channels.view.page = Page::Info;
        assert!(!controller.channel_completion_is_current(&scope, revision));
    }

    #[test]
    fn a_confirmed_mute_updates_only_its_scoped_channel_info() {
        let mut controller = Controller::default();
        controller.workspace.install_rooms(
            super::super::tests::directory_fixture("alpha", &["first", "second"]).rooms,
        );
        controller.workspace.selection.team = "alpha".into();
        controller.live_online = true;
        let show = |controller: &mut Controller, room: &str| {
            controller.workspace.select_room(Some(room.into()));
            controller.show_channel_page(Page::Info);
            controller.install_channel_page(
                0,
                Results::Info(Some(ChannelInfo {
                    name: room.into(),
                    header: String::new(),
                    purpose: String::new(),
                    visibility: ChannelVisibility::Public,
                    muted: Some(false),
                })),
            );
            controller.channels.scope.clone().unwrap()
        };
        let first = show(&mut controller, "first");
        let revision = controller.channels.revision;
        let current = controller.channel_completion_is_current(&first, revision);
        assert!(current);
        controller.install_channel_change(Change::Muted(Some(true)), current, "alpha");
        assert_eq!(controller.channel_panel().info.unwrap().muted, Some(true));

        // The membership event from the server replaces the panel's proof.
        controller.channels.recheck_mute = true;
        controller.membership_revision += 1;
        controller.close_channel_panel_if_moved();
        assert_eq!(controller.channel_panel().page, Page::Info);
        assert!(controller.channel_panel().info.is_none());
        assert!(!controller.channel_completion_is_current(&first, revision));

        let second = show(&mut controller, "second");
        let current = controller.channel_completion_is_current(&first, revision);
        assert!(!current);
        controller.install_channel_change(Change::Muted(Some(true)), current, "alpha");
        let current_info = controller.channel_panel().info.unwrap();
        assert_eq!(current_info.name, "second");
        assert_eq!(current_info.muted, Some(false));

        let revision = controller.channels.revision;
        controller.epoch += 1;
        assert!(!controller.channel_completion_is_current(&second, revision));
    }

    #[test]
    fn generated_channel_names_fit_the_mattermost_url() {
        assert_eq!(channel_name("  Project / CLIENT_42 "), "project-client-42");
        assert_eq!(
            channel_name(&format!("{} xyz", "a".repeat(63))),
            "a".repeat(63)
        );
    }
}
