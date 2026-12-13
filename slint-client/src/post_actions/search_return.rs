use super::{Actions, Client, PostActions, Postroom, Rc};
use crate::{ChannelDirectory, Drafts, MediaPreview, ThreadInbox};
use slint::ComponentHandle;
use tokio::task::JoinSet;

pub(super) struct SearchReturn {
    id: String,
    scroll: f32,
}

impl Actions {
    pub(super) fn park_search(&self, window: &Postroom, id: &str) {
        let global = window.global::<PostActions>();
        let mut state = self.state.borrow_mut();
        state.cancel_read();
        state.search_return = Some(SearchReturn {
            id: id.into(),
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
        if self.state.borrow().search_return.is_none() {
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
            let rooms = state.search.visible_rooms.clone();
            let task = self.runtime.spawn(check_membership(client, rooms));
            state.read = Some(task.abort_handle());
            (state.request, task)
        };
        window.global::<PostActions>().set_checking_return(true);
        let actions = self.clone();
        Some(async move {
            let allowed = matches!(task.await, Ok(true));
            let Some(window) = actions.read_window(session, request, Some(&team)) else {
                return;
            };
            if !allowed || !window.get_signed_in() {
                actions.close();
                if window.get_signed_in() {
                    (actions.report)(
                        session,
                        "The search results are no longer available.".into(),
                    );
                }
                return;
            }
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
            actions.restore_search(&window);
        })
    }

    fn restore_search(&self, window: &Postroom) {
        let (history, index) = {
            let mut state = self.state.borrow_mut();
            state.read = None;
            state.loading = false;
            let Some(history) = state.search_return.take() else {
                return;
            };
            let Some(index) = state.rows.iter().position(|row| row.id == history.id) else {
                drop(state);
                self.close();
                return;
            };
            (history, index)
        };
        let global = window.global::<PostActions>();
        global.set_checking_return(false);
        global.set_can_return_to_results(false);
        global.set_return_scroll(history.scroll);
        global.set_return_focus_index(i32::try_from(index).unwrap_or(-1));
        global.set_return_focus_id(history.id.into());
        self.render(window);
        global.set_visible(true);
    }
}

async fn check_membership(client: Client, rooms: std::collections::HashSet<String>) -> bool {
    // Check each distinct room for this account against the server before
    // publishing any of the old rows. Dropping the set cancels outstanding checks.
    let mut checks = JoinSet::new();
    for room in rooms {
        if checks.len() == 8 && !matches!(checks.join_next().await, Some(Ok(true))) {
            return false;
        }
        let client = client.clone();
        checks.spawn(async move { client.require_draft_file_membership(&room).await.is_ok() });
    }
    while let Some(result) = checks.join_next().await {
        if !matches!(result, Ok(true)) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests;
