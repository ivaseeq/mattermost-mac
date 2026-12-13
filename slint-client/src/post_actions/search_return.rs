use super::{Actions, PostActions, Postroom, Rc};
use crate::{ChannelDirectory, Drafts, MediaPreview, ThreadInbox};
use mm_client::Post;
use slint::ComponentHandle;
use std::collections::HashMap;

pub(super) struct SearchReturn {
    order: Vec<String>,
    anchor: usize,
    scroll: f32,
}

impl SearchReturn {
    fn focus(&self, rows: &[Post]) -> Option<usize> {
        let current: HashMap<_, _> = rows
            .iter()
            .enumerate()
            .map(|(index, row)| (row.id.as_str(), index))
            .collect();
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
        let Some(anchor) = state.rows.iter().position(|row| row.id == id) else {
            return;
        };
        state.cancel_read();
        state.search_return = Some(SearchReturn {
            order: state.rows.iter().map(|row| row.id.clone()).collect(),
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

    fn begin_return(self: &Rc<Self>) -> Option<impl Future<Output = ()> + use<>> {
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
            let targets: Vec<_> = state
                .rows
                .iter()
                .map(|row| (row.id.clone(), row.channel_id.clone()))
                .collect();
            let task = self
                .runtime
                .spawn(async move { client.refresh_search_results(&targets).await });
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
            if !window.get_signed_in() {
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
            actions.restore_search(&window, rows);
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
                .focus(&rows)
                .map(|index| (i32::try_from(index).unwrap_or(-1), rows[index].id.clone()));
            state.search.visible_rooms = rows.iter().map(|row| row.channel_id.clone()).collect();
            state.rows = rows;
            (history.scroll, focus)
        };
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
