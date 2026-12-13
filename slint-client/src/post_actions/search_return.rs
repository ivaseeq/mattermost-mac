use super::{Actions, PostActions, Postroom, Query, Rc};
use crate::{ChannelDirectory, Drafts, MediaPreview, ThreadInbox};
use mm_client::{FileSearchHit, Post};
use slint::ComponentHandle;
use std::collections::HashMap;

enum ReturnRows {
    Posts(Vec<Post>),
    Files(Vec<FileSearchHit>),
}

pub(super) struct SearchReturn {
    order: Vec<String>,
    anchor: usize,
    scroll: f32,
}

impl SearchReturn {
    fn focus<'a>(&self, ids: impl Iterator<Item = &'a str>) -> Option<usize> {
        let current: HashMap<_, _> = ids.enumerate().map(|(index, id)| (id, index)).collect();
        self.order[self.anchor..]
            .iter()
            .chain(self.order[..self.anchor].iter().rev())
            .find_map(|id| current.get(id.as_str()).copied())
    }
}

impl Actions {
    pub(super) fn park_search(&self, window: &Postroom, id: &str) {
        let global = window.global::<PostActions>();
        let mut state = self.state.borrow_mut();
        let order: Vec<_> = if matches!(state.query, Some(Query::Files(_))) {
            state
                .file_rows
                .iter()
                .map(|row| row.target.file_id.clone())
                .collect()
        } else {
            state.rows.iter().map(|row| row.id.clone()).collect()
        };
        let Some(anchor) = order.iter().position(|row| row == id) else {
            return;
        };
        state.cancel_read();
        state.search_return = Some(SearchReturn {
            order,
            anchor,
            scroll: global.get_search_scroll(),
        });
        drop(state);

        global.set_visible(false);
        global.set_return_focus_id("".into());
        self.model.set_vec(Vec::new());
        global.set_can_return_to_results(true);
    }

    pub(super) fn return_to_results(self: &Rc<Self>) {
        if let Some(check) = self.begin_return()
            && slint::spawn_local(check).is_err()
        {
            self.close();
        }
    }

    pub(super) fn begin_return(self: &Rc<Self>) -> Option<impl Future<Output = ()> + use<>> {
        let (client, session) = self.session()?;
        let window = self.window.upgrade()?;
        let team = window.get_selected_team().to_string();
        if self.state.borrow().search_return.is_none()
            || window.get_reading_open()
            || window.global::<PostActions>().get_opening_original()
        {
            return None;
        }
        if !window.get_signed_in()
            || self.state.borrow().search.team.as_deref() != Some(team.as_str())
        {
            self.clear_search();
            return None;
        }
        let (request, task) = {
            let mut state = self.state.borrow_mut();
            if state.loading {
                return None;
            }
            state.cancel_read();
            state.loading = true;
            let task = if let Some(Query::Files(terms)) = state.query.clone() {
                let targets: Vec<_> = state
                    .file_rows
                    .iter()
                    .map(|row| row.target.clone())
                    .collect();
                let team = team.clone();
                self.runtime.spawn(async move {
                    client
                        .refresh_file_names(&team, &terms, &targets)
                        .await
                        .map(ReturnRows::Files)
                })
            } else {
                let targets: Vec<_> = state
                    .rows
                    .iter()
                    .map(|row| (row.id.clone(), row.channel_id.clone()))
                    .collect();
                self.runtime.spawn(async move {
                    client
                        .refresh_search_results(&targets)
                        .await
                        .map(ReturnRows::Posts)
                })
            };
            state.read = Some(task.abort_handle());
            (state.request, task)
        };
        window.global::<PostActions>().set_checking_return(true);
        let actions = self.clone();
        Some(async move {
            let result = task.await;
            let Some(window) = actions.read_window(session, request, Some(&team)) else {
                return;
            };
            let query_changed = matches!(
                &actions.state.borrow().query,
                Some(Query::Files(terms)) if terms != window.global::<PostActions>().get_query().trim()
            );
            if !window.get_signed_in() || query_changed {
                actions.close();
                return;
            }
            let Ok(Ok(rows)) = result else {
                actions.close();
                (actions.report)(
                    session,
                    "The search results are no longer available.".into(),
                );
                return;
            };
            if window.global::<Drafts>().get_visible()
                || window.global::<ThreadInbox>().get_visible()
                || !window
                    .global::<PostActions>()
                    .get_mutation_mode()
                    .is_empty()
                || !window.global::<ChannelDirectory>().get_page().is_empty()
                || !window.global::<MediaPreview>().get_file().is_empty()
                || window.get_appearance_open()
            {
                actions.close();
                return;
            }
            match rows {
                ReturnRows::Posts(rows) => actions.restore_search(&window, rows),
                ReturnRows::Files(rows) => actions.restore_files(&window, rows),
            }
        })
    }

    pub(super) fn invalidate_pending_return(&self) {
        self.state.borrow_mut().cancel_read();
        if let Some(window) = self.window.upgrade() {
            window.global::<PostActions>().set_checking_return(false);
        }
    }

    fn restore_search(&self, window: &Postroom, mut rows: Vec<Post>) {
        let (scroll, focus) = {
            let mut state = self.state.borrow_mut();
            state.read = None;
            state.loading = false;
            let Some(history) = state.search_return.take() else {
                return;
            };
            {
                // A replica can still be behind an edit already confirmed in
                // this client. Suppress it without reviving cached snippets.
                let revisions: HashMap<_, _> = state
                    .rows
                    .iter()
                    .map(|row| (row.id.as_str(), row.edited_at))
                    .collect();
                rows.retain(|row| {
                    revisions
                        .get(row.id.as_str())
                        .is_some_and(|edited_at| row.edited_at >= *edited_at)
                });
            }
            let focus = history
                .focus(rows.iter().map(|row| row.id.as_str()))
                .map(|index| (i32::try_from(index).unwrap_or(-1), rows[index].id.clone()));
            state.search.visible_rooms = rows.iter().map(|row| row.channel_id.clone()).collect();
            state.rows = rows;
            (history.scroll, focus)
        };
        self.present_return(window, scroll, focus);
    }

    fn restore_files(&self, window: &Postroom, mut rows: Vec<FileSearchHit>) {
        let (scroll, focus) = {
            let mut state = self.state.borrow_mut();
            rows.retain(|hit| !state.denied_file_rooms.contains(&hit.target.channel_id));
            state.read = None;
            state.loading = false;
            let Some(history) = state.search_return.take() else {
                return;
            };
            let focus = history
                .focus(rows.iter().map(|row| row.target.file_id.as_str()))
                .map(|index| {
                    (
                        i32::try_from(index).unwrap_or(-1),
                        rows[index].target.file_id.clone(),
                    )
                });
            state.file_rows = rows;
            (history.scroll, focus)
        };
        self.present_return(window, scroll, focus);
    }

    fn present_return(&self, window: &Postroom, scroll: f32, focus: Option<(i32, String)>) {
        let global = window.global::<PostActions>();
        global.set_checking_return(false);
        global.set_can_return_to_results(false);
        let (index, id) = focus.unwrap_or((-1, String::new()));
        global.set_return_scroll(scroll);
        global.set_return_focus_index(index);
        global.set_return_focus_id(id.into());
        self.render(window);
        global.set_visible(true);
    }
}

#[cfg(test)]
mod tests;
