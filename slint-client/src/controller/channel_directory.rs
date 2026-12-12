use super::{Controller, Job, Result, navigation_is_current};
use crate::workspace::Selection;
use mm_client::{
    ChannelMemberPermissions, ChannelVisibility, Client, Error, Me, Room, RosterMember,
};
use tokio::task::AbortHandle;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum Page {
    #[default]
    Closed,
    Browse,
    Create,
    Members,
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
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Scope {
    epoch: u64,
    intent: u64,
    selection: Selection,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Panel {
    pub page: Page,
    pub title: String,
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

#[derive(Default)]
pub(super) struct State {
    pub(super) view: Panel,
    scope: Option<Scope>,
    read: Option<AbortHandle>,
    write: bool,
    revision: u64,
    query: String,
    page: usize,
}

impl State {
    fn close(&mut self) {
        if let Some(read) = self.read.take() {
            read.abort();
        }
        self.revision = self.revision.wrapping_add(1);
        self.view = Panel::default();
        self.scope = None;
        self.query.clear();
        self.page = 0;
    }

    fn accepts(&self, scope: &Scope, revision: u64) -> bool {
        self.scope.as_ref() == Some(scope) && self.revision == revision
    }
}

pub(super) enum Completion {
    Read(Scope, u64, usize, Result<Results>),
    Write(Scope, u64, Result<Change>),
}

pub(super) enum Results {
    Rooms(Vec<Room>, bool),
    Members(Vec<RosterMember>, bool, Result<ChannelMemberPermissions>),
    Candidates(Vec<Me>, ChannelMemberPermissions),
    People(Vec<Me>),
}

pub(super) enum Change {
    Open(Room),
    Left(String),
    Members(String, String),
}

impl Controller {
    fn channel_scope(&self) -> Scope {
        Scope {
            epoch: self.epoch,
            intent: self.intent,
            selection: self.workspace.selection.clone(),
        }
    }

    pub(super) fn close_channel_panel_if_moved(&mut self) {
        if self
            .channels
            .scope
            .as_ref()
            .is_some_and(|scope| scope != &self.channel_scope())
        {
            self.channels.close();
        }
    }

    pub(super) fn channel_panel(&self) -> Panel {
        if self.channels.scope.as_ref() == Some(&self.channel_scope()) {
            self.channels.view.clone()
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
                    || self.channels.scope.as_ref() != Some(&self.channel_scope())
                    || !panel.permissions.manage_members => {}
            Action::Show(page) => self.show_channel_page(page),
            _ if self.channels.scope.as_ref() != Some(&self.channel_scope()) => {}
            Action::Search(query) if !self.channels.write => {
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
            _ if panel.saving || panel.loading || self.channels.write => {}
            action => self.change_channel(action),
        }
    }

    fn show_channel_page(&mut self, page: Page) {
        self.channels.close();
        if page == Page::Closed {
            return;
        }
        let scope = self.channel_scope();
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
        if matches!(page, Page::Browse | Page::Members | Page::Add) {
            self.load_channel_page(0);
        }
    }

    fn load_channel_page(&mut self, page: usize) {
        let Some((client, scope)) = self.client.clone().zip(self.channels.scope.clone()) else {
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
        self.channels.read = Some(self.jobs.spawn(async move {
            let result =
                read_page(&client, &scope.selection, mode, team_channel, &term, page).await;
            Job::Channel(Completion::Read(scope, revision, page, result))
        }));
    }

    fn change_channel(&mut self, action: Action) {
        let Some((client, scope)) = self.client.clone().zip(self.channels.scope.clone()) else {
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
        self.jobs.spawn(async move {
            let result = write.apply(&client, &scope.selection.team).await;
            Job::Channel(Completion::Write(scope, revision, result))
        });
    }

    pub(super) fn complete_channel(&mut self, job: Completion) {
        let (scope, revision) = match &job {
            Completion::Read(scope, revision, ..) | Completion::Write(scope, revision, ..) => {
                (scope, *revision)
            }
        };
        if !self.current(scope.epoch) {
            return;
        }
        let current = self.channels.accepts(scope, revision)
            && *scope == self.channel_scope()
            && navigation_is_current(&self.navigation, scope.intent);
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
                        panel.error = error.to_string();
                    }
                }
            }
            Completion::Write(_, _, result) => {
                self.channels.write = false;
                self.channels.view.saving = false;
                match result {
                    Ok(change) => self.install_channel_change(change, current),
                    Err(error) if error.is_unauthorized() => self.expired(),
                    Err(error) => {
                        if current {
                            self.channels.view.error = error.to_string();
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
        }
    }

    fn install_channel_change(&mut self, change: Change, current: bool) {
        match change {
            Change::Open(room) if current => {
                let id = room.id.clone();
                self.denied.remove(&id);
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
                self.workspace.known_rooms.remove(&id);
                let mut rooms = std::mem::take(&mut self.workspace.rooms);
                rooms.retain(|room| room.id != id);
                if self.workspace.install_rooms(rooms) {
                    self.active_context = None;
                    self.restart_view();
                }
            }
            Change::Members(room, notice)
                if self.channels.scope.as_ref().is_some_and(|scope| {
                    scope.selection.room.as_deref() == Some(&room) && scope == &self.channel_scope()
                }) && matches!(self.channels.view.page, Page::Members | Page::Add) =>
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
        _ => return Err(Error::InvalidInput("Select a directory to search.")),
    })
}

enum Write {
    Join(Room),
    Create(String, String, ChannelVisibility),
    Conversation(Vec<String>),
    Leave(String),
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
    fn a_prior_read_is_rejected_after_a_new_search_or_reopening_a_panel() {
        let scope = Scope {
            epoch: 1,
            intent: 2,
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
        controller.channels.scope = Some(controller.channel_scope());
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
    fn generated_channel_names_fit_the_mattermost_url() {
        assert_eq!(channel_name("  Project / CLIENT_42 "), "project-client-42");
        assert_eq!(
            channel_name(&format!("{} xyz", "a".repeat(63))),
            "a".repeat(63)
        );
    }
}
