use super::{
    ActionRow, Actions, HashMap, HashSet, Model, PostActions, Postroom, Query, Rc, ViewState,
    label_rooms,
};
use mm_client::{Error, FileSearchHit, FileSearchPage};
use slint::ComponentHandle;

impl ViewState {
    fn accept_files(&mut self, result: FileSearchPage, page: u32) {
        let incoming: HashSet<_> = result.order.iter().map(String::as_str).collect();
        let mut verified: HashMap<_, _> = result
            .hits
            .into_iter()
            .filter(|hit| !self.denied_file_rooms.contains(&hit.target.channel_id))
            .map(|hit| (hit.target.file_id.clone(), hit))
            .collect();
        self.file_rows.retain_mut(|hit| {
            if let Some(fresh) = verified.remove(&hit.target.file_id) {
                if hit.target != fresh.target {
                    return false;
                }
                *hit = fresh;
            } else if incoming.contains(hit.target.file_id.as_str()) {
                return false;
            }
            result.allowed_rooms.contains(&hit.target.channel_id)
        });
        self.file_rows.extend(
            result
                .order
                .iter()
                .filter_map(|id| verified.remove(id))
                .filter(|hit| self.search.seen_ids.insert(hit.target.file_id.clone())),
        );
        let mut found_new_candidate = false;
        for id in &result.order {
            found_new_candidate |= self.file_candidates.insert(id.clone());
        }
        let repeated = page > 0 && !result.order.is_empty() && !found_new_candidate;
        self.next_page = page.saturating_add(1);
        self.has_more = self
            .search
            .complete(page, result.order, result.can_probe_next)
            && page < u32::MAX;
        if repeated {
            self.search.stop = Some("repeated");
            self.has_more = false;
        }
    }
}

impl Actions {
    pub(super) fn retire_file_room(&self, room: &str) -> bool {
        let Some(window) = self.window.upgrade() else {
            return false;
        };
        {
            let mut state = self.state.borrow_mut();
            if state.channel_files.is_some()
                || !matches!(state.query, Some(Query::Files(_)))
                || state.search.team.as_deref() != Some(window.get_selected_team().as_str())
            {
                return false;
            }
            state.denied_file_rooms.insert(room.to_owned());
            state.file_rows.retain(|row| row.target.channel_id != room);
        }
        self.render(&window);
        true
    }

    pub(super) fn switch_file_tab(&self, files: bool) {
        if self.session().is_none() {
            return;
        }
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let global = window.global::<PostActions>();
        if !global.get_visible()
            || global.get_link_mode()
            || global.get_filters_open()
            || global.get_saved_mode()
            || global.get_mentions_mode()
            || global.get_pinned_mode()
        {
            return;
        }
        self.leave_channel_files(&window);
        if global.get_file_mode() == files {
            return;
        }
        let query = global.get_query();
        self.clear_search();
        let next = {
            let mut state = self.state.borrow_mut();
            if files {
                state.message_draft = query;
                state.file_draft.clone()
            } else {
                state.file_draft = query;
                state.message_draft.clone()
            }
        };
        global.set_query(next);
        global.set_file_mode(files);
        global.set_file_unavailable(false);
        global.set_file_input_error(false);
    }

    pub(super) fn submit_files(self: &Rc<Self>, window: &Postroom, text: &str) {
        let global = window.global::<PostActions>();
        if !text.chars().any(char::is_alphanumeric)
            || text.chars().count() > 256
            || text.chars().any(char::is_control)
        {
            global.set_file_input_error(true);
            return;
        }
        if window.get_selected_team().is_empty() {
            global.set_file_unavailable(true);
            return;
        }
        self.clear_search();
        global.set_file_input_error(false);
        global.set_file_unavailable(false);
        global.set_search_scroll(0.);
        self.fetch_files(text.to_owned(), 0);
    }

    pub(super) fn fetch_files(self: &Rc<Self>, terms: String, page: u32) {
        if let Some(fetch) = self.begin_file_fetch(terms, page)
            && slint::spawn_local(fetch).is_err()
        {
            self.close();
        }
    }

    fn begin_file_fetch(
        self: &Rc<Self>,
        terms: String,
        page: u32,
    ) -> Option<impl Future<Output = ()> + use<>> {
        let (client, session) = self.session()?;
        let window = self.window.upgrade()?;
        let team = window.get_selected_team().to_string();
        let global = window.global::<PostActions>();
        if !window.get_signed_in()
            || !global.get_visible()
            || !global.get_file_mode()
            || team.is_empty()
            || terms != global.get_query().trim()
        {
            return None;
        }
        let (request, retained_rooms) = {
            let mut state = self.state.borrow_mut();
            if state.search.team.as_ref().is_some_and(|old| old != &team) {
                return None;
            }
            state.cancel_read();
            state.loading = true;
            state.query = Some(Query::Files(terms.clone()));
            state.search.team = Some(team.clone());
            let rooms = state
                .file_rows
                .iter()
                .map(|hit| hit.target.channel_id.clone())
                .collect();
            (state.request, rooms)
        };
        global.set_busy(true);
        global.set_search_page_error("".into());
        global.set_error_text("".into());
        // Earlier results remain private until the new page's fresh
        // authorization view can retire rooms removed while paging.
        self.model.set_vec(Vec::new());
        let scroll = global.get_search_scroll();
        let scope = team.clone();
        let text = terms.clone();
        let task = self.runtime.spawn(async move {
            client
                .search_file_names(&scope, &text, page, &retained_rooms)
                .await
        });
        self.state.borrow_mut().read = Some(task.abort_handle());
        let actions = self.clone();
        Some(async move {
            let outcome = task.await.unwrap_or(Err(Error::Transport));
            let Some(window) = actions.read_window(session, request, Some(&team)) else {
                return;
            };
            let global = window.global::<PostActions>();
            if !window.get_signed_in() || terms != global.get_query().trim() {
                actions.clear_search();
                return;
            }
            {
                let mut state = actions.state.borrow_mut();
                state.loading = false;
                state.read = None;
            }
            match outcome {
                Ok(result) => {
                    actions.state.borrow_mut().accept_files(result, page);
                    actions.reset_search_feedback(&window);
                    actions.render(&window);
                    global.set_file_scroll_offset(scroll);
                    global.set_file_scroll_revision(
                        global.get_file_scroll_revision().wrapping_add(1),
                    );
                }
                Err(error) if error.status() == Some(501) => {
                    actions.clear_search();
                    global.set_file_unavailable(true);
                    return;
                }
                Err(error) => {
                    let denied = matches!(error.status(), Some(401 | 403 | 404));
                    actions.fail_page(&window, page, &error.to_string(), denied);
                    // An incomplete authorization view cannot republish the
                    // held rows. Retry uses the same server offset.
                    actions.model.set_vec(Vec::new());
                }
            }
            global.set_searched(true);
            global.set_busy(false);
        })
    }

    pub(super) fn open_file(self: &Rc<Self>, file_id: &str) {
        if let Some(check) = self.begin_open_file(file_id)
            && slint::spawn_local(check).is_err()
        {
            self.close();
        }
    }

    fn begin_open_file(self: &Rc<Self>, file_id: &str) -> Option<impl Future<Output = ()> + use<>> {
        let (client, session) = self.session()?;
        let window = self.window.upgrade()?;
        let global = window.global::<PostActions>();
        let team = window.get_selected_team().to_string();
        if !window.get_signed_in()
            || !global.get_visible()
            || !global.get_file_mode()
            || global.get_busy()
        {
            return None;
        }
        let (target, terms) = {
            let state = self.state.borrow();
            let Some(Query::Files(terms)) = &state.query else {
                return None;
            };
            if state.search.team.as_deref() != Some(team.as_str())
                || terms != global.get_query().trim()
            {
                return None;
            }
            // Only a currently presented result can initiate navigation.
            let target = state
                .file_rows
                .iter()
                .find(|hit| hit.target.file_id == file_id)?
                .target
                .clone();
            (target, terms.clone())
        };
        if !self.model.iter().any(|row| row.id == file_id) {
            return None;
        }
        self.park_search(&window, file_id);
        // This is also the existing route fence: a second navigation calls
        // Reload when a parked verification is pending.
        global.set_checking_return(true);
        let scope = team.clone();
        let text = terms.clone();
        let post_id = target.post_id.clone();
        let task = self
            .runtime
            .spawn(async move { client.refresh_file_names(&scope, &text, &[target]).await });
        let request = {
            let mut state = self.state.borrow_mut();
            state.loading = true;
            state.read = Some(task.abort_handle());
            state.request
        };
        let actions = self.clone();
        Some(async move {
            let outcome = task.await;
            let Some(window) = actions.read_window(session, request, Some(&team)) else {
                return;
            };
            let global = window.global::<PostActions>();
            if !window.get_signed_in() || terms != global.get_query().trim() {
                actions.close();
                return;
            }
            {
                let mut state = actions.state.borrow_mut();
                state.loading = false;
                state.read = None;
            }
            global.set_checking_return(false);
            if matches!(outcome, Ok(Ok(ref hits)) if hits.first().is_some_and(|hit|
                hit.target.post_id == post_id &&
                !actions.state.borrow().denied_file_rooms.contains(&hit.target.channel_id)))
            {
                (actions.open_result)(post_id);
            } else {
                (actions.report)(
                    session,
                    "The file could not be confirmed in its original message.".into(),
                );
            }
        })
    }
}

pub(super) fn file_rows(window: &Postroom, hits: &[FileSearchHit]) -> Vec<ActionRow> {
    use chrono::{DateTime, Datelike, Local, Timelike};
    let mut rows: Vec<_> = hits
        .iter()
        .map(|hit| {
            let time = (hit.created_at > 0)
                .then(|| DateTime::from_timestamp_millis(hit.created_at))
                .flatten()
                .map(|stamp| stamp.with_timezone(&Local));
            ActionRow {
                id: hit.target.file_id.as_str().into(),
                channel_id: hit.target.channel_id.as_str().into(),
                filename: hit.name.as_str().into(),
                file_count: 1,
                month: time.map_or(0, |stamp| stamp.month() as i32),
                day: time.map_or(0, |stamp| stamp.day() as i32),
                time: time
                    .map(|stamp| {
                        format!(
                            "{} · {:02}:{:02}",
                            stamp.year(),
                            stamp.hour(),
                            stamp.minute()
                        )
                        .into()
                    })
                    .unwrap_or_default(),
                thread_reply: hit.thread_reply,
                ..Default::default()
            }
        })
        .collect();
    label_rooms(window, &mut rows);
    rows
}

#[cfg(test)]
mod tests;
