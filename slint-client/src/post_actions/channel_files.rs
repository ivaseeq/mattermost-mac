use super::{Actions, Model, PostActions, Postroom, Rc};
use mm_client::{ChannelFilesBefore, Error};
use slint::ComponentHandle;

#[derive(Clone)]
enum HistoryPage {
    Latest,
    Before(ChannelFilesBefore),
}

pub(super) struct ChannelFiles {
    team: String,
    channel: String,
    older: Option<ChannelFilesBefore>,
    retry: Option<HistoryPage>,
}

impl ChannelFiles {
    fn matches(&self, window: &Postroom) -> bool {
        window.get_signed_in()
            && window.get_selected_team() == self.team.as_str()
            && window.get_selected_room() == self.channel.as_str()
    }
}

impl Actions {
    pub(super) fn toggle_channel_files(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        if self.leave_channel_files(&window) {
            return;
        }
        if self.enter_channel_files(&window) {
            self.show_channel_file_page(false);
        }
    }

    fn enter_channel_files(&self, window: &Postroom) -> bool {
        if self.session().is_none() {
            return false;
        }
        let global = window.global::<PostActions>();
        let channel = window.get_selected_room().to_string();
        if !global.get_visible()
            || !global.get_file_mode()
            || !window.get_signed_in()
            || channel.is_empty()
        {
            return false;
        }

        self.clear_search();
        self.state.borrow_mut().channel_files = Some(ChannelFiles {
            team: window.get_selected_team().to_string(),
            channel,
            older: None,
            retry: None,
        });
        global.set_channel_files_may_skip(false);
        global.set_channel_files_mode(true);
        true
    }

    pub(super) fn leave_channel_files(&self, window: &Postroom) -> bool {
        if !self.invalidate_channel_files(window) {
            return false;
        }
        self.state.borrow_mut().channel_files = None;
        window.global::<PostActions>().set_channel_files_mode(false);
        true
    }

    pub(super) fn invalidate_channel_files(&self, window: &Postroom) -> bool {
        {
            let mut state = self.state.borrow_mut();
            let Some(scope) = state.channel_files.as_mut() else {
                return false;
            };
            scope.older = None;
            scope.retry = None;
            state.cancel_read();
            state.file_rows.clear();
            state.has_more = false;
        }
        self.model.set_vec(Vec::new());
        let global = window.global::<PostActions>();
        global.set_channel_file_unavailable(false);
        global.set_channel_files_may_skip(false);
        global.set_searched(false);
        global.set_busy(false);
        global.set_has_more(false);
        self.reset_search_feedback(window);
        true
    }

    pub(super) fn show_channel_file_page(self: &Rc<Self>, older_or_retry: bool) {
        if let Some(fetch) = self.begin_channel_file_page(older_or_retry)
            && slint::spawn_local(fetch).is_err()
        {
            self.close();
        }
    }

    fn begin_channel_file_page(
        self: &Rc<Self>,
        older_or_retry: bool,
    ) -> Option<impl Future<Output = ()> + use<>> {
        let (client, session) = self.session()?;
        let window = self.window.upgrade()?;
        let global = window.global::<PostActions>();
        if !global.get_visible() || !global.get_channel_files_mode() {
            return None;
        }
        let (team, channel, page, generation) = {
            let mut state = self.state.borrow_mut();
            let scope = state.channel_files.as_ref()?;
            if !scope.matches(&window) || state.loading {
                return None;
            }
            let page = if older_or_retry {
                scope
                    .retry
                    .clone()
                    .or_else(|| scope.older.clone().map(HistoryPage::Before))?
            } else {
                HistoryPage::Latest
            };
            let team = scope.team.clone();
            let channel = scope.channel.clone();
            state.cancel_read();
            state.loading = true;
            state.file_rows.clear();
            (team, channel, page, state.request)
        };
        self.model.set_vec(Vec::new());
        self.reset_search_feedback(&window);
        global.set_channel_file_unavailable(false);
        global.set_channel_files_may_skip(false);
        global.set_busy(true);
        global.set_searched(false);
        let requested = page.clone();
        let task = self.runtime.spawn(async move {
            let before = match &requested {
                HistoryPage::Latest => None,
                HistoryPage::Before(before) => Some(before),
            };
            client.channel_files_page(&team, &channel, before).await
        });
        self.state.borrow_mut().read = Some(task.abort_handle());
        let actions = self.clone();
        Some(async move {
            let outcome = task.await.unwrap_or(Err(Error::Transport));
            let Some(window) = actions.channel_file_window(session, generation) else {
                return;
            };
            let global = window.global::<PostActions>();
            let mut state = actions.state.borrow_mut();
            state.read = None;
            state.loading = false;
            let scope = state
                .channel_files
                .as_mut()
                .expect("checked channel file scope");
            match outcome {
                Ok(result) => {
                    scope.older = result.older;
                    scope.retry = None;
                    state.has_more = scope.older.is_some();
                    state.file_rows = result.files;
                    drop(state);
                    actions.render(&window);
                    global.set_channel_files_may_skip(result.may_skip_at_boundary);
                    global.set_file_scroll_offset(0.0);
                    global.set_file_scroll_revision(
                        global.get_file_scroll_revision().wrapping_add(1),
                    );
                    global.set_searched(true);
                }
                Err(error) => {
                    let denied = matches!(error.status(), Some(401 | 403 | 404));
                    scope.retry = (!denied).then_some(page);
                    scope.older = None;
                    state.has_more = false;
                    drop(state);
                    global.set_has_more(false);
                    global.set_retry_search(!denied);
                    global.set_search_page_error(error.to_string().into());
                }
            }
            global.set_busy(false);
        })
    }

    pub(super) fn open_channel_file(self: &Rc<Self>, id: &str) {
        if let Some(check) = self.begin_open_channel_file(id)
            && slint::spawn_local(check).is_err()
        {
            self.close();
        }
    }

    fn begin_open_channel_file(
        self: &Rc<Self>,
        id: &str,
    ) -> Option<impl Future<Output = ()> + use<>> {
        let (client, session) = self.session()?;
        let window = self.window.upgrade()?;
        let global = window.global::<PostActions>();
        if !global.get_visible()
            || !global.get_channel_files_mode()
            || !self.model.iter().any(|row| row.id == id)
        {
            return None;
        }
        let (team, target, generation) = {
            let mut state = self.state.borrow_mut();
            let scope = state.channel_files.as_ref()?;
            if state.loading || !scope.matches(&window) {
                return None;
            }
            let team = scope.team.clone();
            let target = state
                .file_rows
                .iter()
                .find(|file| file.target.file_id == id && file.target.channel_id == scope.channel)?
                .target
                .clone();
            state.cancel_read();
            state.loading = true;
            state.file_rows.clear();
            (team, target, state.request)
        };
        self.model.set_vec(Vec::new());
        global.set_busy(true);
        global.set_searched(false);
        let post_id = target.post_id.clone();
        let task = self
            .runtime
            .spawn(async move { client.confirm_channel_file(&team, &target).await });
        self.state.borrow_mut().read = Some(task.abort_handle());
        let actions = self.clone();
        Some(async move {
            let outcome = task.await;
            let Some(window) = actions.channel_file_window(session, generation) else {
                return;
            };
            match outcome {
                Ok(Ok(true)) => {
                    actions.close();
                    (actions.open_result)(post_id);
                }
                outcome => {
                    actions.invalidate_channel_files(&window);
                    let global = window.global::<PostActions>();
                    if let Ok(Err(error)) = outcome {
                        global.set_search_page_error(error.to_string().into());
                    } else {
                        global.set_channel_file_unavailable(true);
                    }
                }
            }
        })
    }

    fn channel_file_window(&self, session: u64, generation: u64) -> Option<Postroom> {
        let window = self.read_window(session, generation, None)?;
        let global = window.global::<PostActions>();
        let matches = self
            .state
            .borrow()
            .channel_files
            .as_ref()
            .is_some_and(|scope| scope.matches(&window));
        if !matches || !global.get_visible() || !global.get_channel_files_mode() {
            self.close();
            return None;
        }
        Some(window)
    }
}

#[cfg(test)]
mod tests;
