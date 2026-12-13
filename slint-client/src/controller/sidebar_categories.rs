use super::{Controller, Job, navigation_is_current};
use mm_client::{SidebarCategories, SidebarCategory, SidebarCategoryChange, SidebarCategoryError};
use std::sync::Arc;
use tokio::task::AbortHandle;

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Panel {
    pub team: String,
    pub rows: Arc<Vec<SidebarCategory>>,
    pub open: bool,
    pub loading: bool,
    pub saving: bool,
    pub available: bool,
    pub revision: u64,
    pub applied: u64,
    pub error: String,
    pub error_in_sidebar: bool,
}

pub(crate) enum Action {
    Open,
    Close,
    Refresh,
    Change(u64, SidebarCategoryChange),
    Adjacent(u64, String, i8),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Scope {
    epoch: u64,
    team: String,
    revision: u64,
}

pub(super) struct Completion {
    scope: Scope,
    result: Result<SidebarCategories, SidebarCategoryError>,
    write: Option<WriteScope>,
}

struct WriteScope {
    moved: Option<String>,
    membership_add: Option<super::channel_directory::MembershipAddStamp>,
    membership: u64,
    intent: u64,
}

struct Pending {
    scope: Scope,
    task: AbortHandle,
}

#[derive(Default)]
pub(super) struct State {
    scope: Scope,
    panel: Panel,
    catalog: Option<SidebarCategories>,
    reading: Option<Pending>,
    writing: Option<Pending>,
    dirty: bool,
    panel_intent: u64,
}

impl State {
    pub(super) fn invalidate(&mut self) {
        self.scope.revision = self.scope.revision.wrapping_add(1);
        self.dirty = true;
    }

    pub(super) fn retire(&mut self) {
        for pending in self.reading.take().into_iter().chain(self.writing.take()) {
            pending.task.abort();
        }
        *self = Self::default();
    }

    fn sync(&mut self, epoch: u64, team: &str) {
        if self.scope.epoch != epoch || self.scope.team != team {
            let revision = self.scope.revision.wrapping_add(1);
            if let Some(reading) = self.reading.take() {
                reading.task.abort();
            }
            let writing = self.writing.take().filter(|pending| {
                if pending.scope.epoch == epoch {
                    true
                } else {
                    pending.task.abort();
                    false
                }
            });
            *self = Self {
                scope: Scope {
                    epoch,
                    team: team.into(),
                    revision,
                },
                dirty: !team.is_empty(),
                writing,
                ..Self::default()
            };
        }
    }

    fn install(&mut self, catalog: Option<SidebarCategories>) {
        self.panel.available = catalog.is_some();
        self.panel.rows = catalog.as_ref().map_or_else(Default::default, |catalog| {
            if self.panel.rows.as_slice() == catalog.categories() {
                Arc::clone(&self.panel.rows)
            } else {
                Arc::new(catalog.categories().to_vec())
            }
        });
        self.catalog = catalog;
        self.scope.revision = self.scope.revision.wrapping_add(1);
    }

    fn current(&self, scope: &Scope) -> bool {
        &self.scope == scope
    }
}

fn adjacent_order(rows: &[SidebarCategory], id: &str, direction: i8) -> Option<Vec<String>> {
    let index = rows.iter().position(|row| row.id == id)?;
    let next = match direction {
        -1 => index.checked_sub(1)?,
        1 => index.checked_add(1)?,
        _ => return None,
    };
    if next >= rows.len() {
        return None;
    }
    let mut ids: Vec<_> = rows.iter().map(|row| row.id.clone()).collect();
    ids.swap(index, next);
    Some(ids)
}

impl Controller {
    pub(super) fn categories_writing(&self) -> bool {
        self.sidebar_categories.writing.is_some()
    }

    pub(super) fn reconcile_sidebar_categories(&mut self) {
        let state = &mut self.sidebar_categories;
        let team = &self.workspace.selection.team;
        state.sync(self.epoch, team);
        if state.panel.open && state.panel_intent != self.intent {
            state.panel.open = false;
        }
        if !state.dirty
            || state.reading.is_some()
            || state
                .writing
                .as_ref()
                .is_some_and(|pending| &pending.scope.team == team)
            || team.is_empty()
            || self.favorite_pending
        {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        let scope = state.scope.clone();
        state.dirty = false;
        let ticket = scope.clone();
        let task = self.jobs.spawn(async move {
            let result = client
                .sidebar_categories(&scope.team)
                .await
                .map_err(Into::into);
            Job::SidebarCategories(Completion {
                scope,
                result,
                write: None,
            })
        });
        state.reading = Some(Pending {
            scope: ticket,
            task,
        });
    }

    pub(super) fn sidebar_categories_panel(&self) -> Panel {
        let state = &self.sidebar_categories;
        if !self.current(state.scope.epoch) || state.scope.team != self.workspace.selection.team {
            return Panel::default();
        }
        Panel {
            team: state.scope.team.clone(),
            revision: state.scope.revision,
            loading: state.dirty || state.reading.is_some(),
            saving: state.writing.is_some() || self.favorite_pending,
            ..state.panel.clone()
        }
    }

    pub(super) fn sidebar_categories_action(&mut self, epoch: u64, team: String, action: Action) {
        if !self.current(epoch)
            || team.is_empty()
            || team != self.workspace.selection.team
            || !navigation_is_current(&self.navigation, self.intent)
        {
            return;
        }
        let state = &mut self.sidebar_categories;
        state.sync(epoch, &team);
        let (expected, change) = match action {
            Action::Open => {
                state.panel.open = true;
                state.panel_intent = self.intent;
                state.panel.error_in_sidebar = false;
                return;
            }
            Action::Close => {
                state.panel.open = false;
                return;
            }
            Action::Refresh if state.writing.is_none() => {
                state.panel.error.clear();
                state.invalidate();
                return;
            }
            Action::Refresh => return,
            Action::Change(expected, change) => (expected, change),
            Action::Adjacent(expected, id, direction) => {
                let Some(ids) = adjacent_order(&state.panel.rows, &id, direction) else {
                    return;
                };
                (expected, SidebarCategoryChange::Reorder { ids })
            }
        };
        if self.favorite_pending
            || state.writing.is_some()
            || state.reading.is_some()
            || state.dirty
        {
            return;
        }
        if expected != state.scope.revision {
            state.panel.error = "The categories changed. Select the action again.".into();
            return;
        }
        let Some((client, catalog)) = self.client.clone().zip(state.catalog.clone()) else {
            return;
        };
        let moved =
            match &change {
                SidebarCategoryChange::MoveChannel { channel_id, .. } => {
                    if self.workspace.selection.room.as_deref() != Some(channel_id.as_str())
                        || self.denied.contains_key(channel_id)
                        || !self.workspace.rooms.iter().any(|room| {
                            &room.id == channel_id && !room.direct && room.team_id == team
                        })
                    {
                        return;
                    }
                    Some(channel_id.clone())
                }
                _ => None,
            };
        let scope = state.scope.clone();
        state.panel.error.clear();
        state.panel.error_in_sidebar = false;
        let write = Some(WriteScope {
            membership_add: moved
                .as_deref()
                .map(|id| self.membership_add_stamp(&scope.team, id)),
            moved,
            membership: self.membership_revision,
            intent: self.intent,
        });
        let ticket = scope.clone();
        let task = self.jobs.spawn(async move {
            let result = client
                .change_sidebar_categories(&catalog, change)
                .await
                .map(|update| update.catalog);
            Job::SidebarCategories(Completion {
                scope,
                result,
                write,
            })
        });
        self.sidebar_categories.writing = Some(Pending {
            scope: ticket,
            task,
        });
    }

    pub(super) fn complete_sidebar_categories(&mut self, completion: Completion) {
        let Completion {
            scope,
            result,
            write,
        } = completion;
        if !self.current(scope.epoch) {
            return;
        }
        if let (Some(write), Err(SidebarCategoryError::MembershipMissing)) = (&write, &result)
            && let Some(room) = &write.moved
        {
            self.reject_room_membership_with_stamp(
                room,
                &scope.team,
                Some(write.membership),
                write.membership_add.as_ref(),
            );
        }
        let state = &mut self.sidebar_categories;
        let task = if write.is_some() {
            &mut state.writing
        } else {
            &mut state.reading
        };
        let completed = task.as_ref().is_some_and(|pending| pending.scope == scope);
        if completed {
            *task = None;
        }
        if scope.team != self.workspace.selection.team || !state.current(&scope) {
            // The server normally publishes its own category event before
            // the write returns. Retire that obsolete catalog but acknowledge
            // the confirmed action in the same open panel.
            if completed
                && scope.team == self.workspace.selection.team
                && state.panel.open
                && write
                    .as_ref()
                    .is_some_and(|write| write.intent == self.intent)
                && result.is_ok()
            {
                state.panel.applied = state.panel.applied.wrapping_add(1);
            }
            return;
        }
        match result {
            Ok(catalog) => {
                state.install(Some(catalog));
                if write.is_some() {
                    state.panel.applied = state.panel.applied.wrapping_add(1);
                    // Keep the ordinary Favorites route consistent too.
                    self.refresh_favorites();
                }
            }
            Err(SidebarCategoryError::Api(error) | SidebarCategoryError::Unconfirmed(error))
                if error.is_unauthorized() =>
            {
                self.expired()
            }
            Err(error) => {
                state.panel.error = error.to_string();
                state.panel.error_in_sidebar |= write.is_some() && !state.panel.open;
                if write.is_none() || matches!(error, SidebarCategoryError::MembershipMissing) {
                    state.install(None);
                }
                if matches!(
                    error,
                    SidebarCategoryError::Conflict
                        | SidebarCategoryError::Unconfirmed(_)
                        | SidebarCategoryError::MembershipMissing
                ) {
                    state.invalidate();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn late_denial_from_a_prior_team_does_not_replace_the_current_panel() {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = format!("http://{}", listener.local_addr().unwrap());
            let (client, ()) = tokio::join!(mm_client::Client::resume(&address, "fixture"), async {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (headers, _) = super::super::send_tests::request_with_headers(&mut socket).await;
                assert!(headers.starts_with("GET /api/v4/users/me HTTP/1.1"));
                let body = r#"{"id":"viewer","username":"fixture"}"#;
                socket.write_all(format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()
                ).as_bytes()).await.unwrap();
            });
            let mut ctrl = Controller::default();
            ctrl.client = Some(client.unwrap());
            ctrl.workspace.selection.team = "alpha".into();
            ctrl.sidebar_categories_action(ctrl.epoch, "alpha".into(), Action::Open);
            let old = ctrl.sidebar_categories.scope.clone();
            ctrl.workspace.selection.team = "beta".into();
            ctrl.sidebar_categories_action(ctrl.epoch, "beta".into(), Action::Open);
            let denied = SidebarCategoryError::Api(mm_client::Error::Http(
                403_u16.try_into().unwrap()
            ));
            ctrl.complete_sidebar_categories(Completion { scope: old.clone(), result: Err(denied), write: None });
            let panel = ctrl.sidebar_categories_panel();
            assert!(panel.open && panel.error.is_empty());
            assert_eq!(panel.team, "beta");

            let beta = ctrl.sidebar_categories.scope.clone();
            ctrl.sidebar_categories.dirty = false;
            ctrl.complete_sidebar_categories(Completion { scope: beta, result: Err(denied), write: None });
            let panel = ctrl.sidebar_categories_panel();
            assert!(panel.open && !panel.loading && !panel.available);
            assert!(!panel.error.is_empty());
            assert!(ctrl.client.is_some());

            ctrl.workspace.selection.team = "alpha".into();
            ctrl.sidebar_categories_action(ctrl.epoch, "alpha".into(), Action::Open);
            ctrl.complete_sidebar_categories(Completion { scope: old, result: Err(denied), write: None });
            assert!(ctrl.sidebar_categories_panel().error.is_empty());
        }).await.unwrap();
    }

    #[test]
    fn relative_reorder_keeps_every_id_and_moves_only_adjacent_rows() {
        let rows: Vec<SidebarCategory> = ["favorites", "work", "channels", "dm"]
            .into_iter()
            .map(|id| {
                serde_json::from_value(serde_json::json!({
                    "id": id, "type": "custom", "user_id": "viewer", "team_id": "alpha",
                    "display_name": id, "sorting": "manual", "channel_ids": [],
                    "muted": false, "collapsed": false,
                }))
                .unwrap()
            })
            .collect();
        assert_eq!(
            adjacent_order(&rows, "work", 1).unwrap(),
            ["favorites", "channels", "work", "dm"]
        );
        assert_eq!(
            adjacent_order(&rows, "work", -1).unwrap(),
            ["work", "favorites", "channels", "dm"]
        );
        assert!(adjacent_order(&rows, "favorites", -1).is_none());
        assert!(adjacent_order(&rows, "dm", 1).is_none());
    }

    #[test]
    fn live_invalidation_retires_an_earlier_read_even_in_the_same_team() {
        let mut state = State::default();
        state.sync(7, "alpha");
        let old = state.scope.clone();
        state.invalidate();
        assert!(!state.current(&old));
        assert!(state.current(&state.scope));
        state.sync(8, "alpha");
        assert!(!state.current(&old));
    }
}
