use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;

use mm_client::{ActionPage, Client, FileSearchHit, Post};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel, Weak};
use tokio::{runtime::Handle, sync::mpsc, task::AbortHandle};

use crate::{ActionRow, PostActions, Postroom};

mod channel_files;
mod file_search;
mod filters;
mod mutations;
mod search_return;
#[cfg(test)]
mod search_revocation_test;
use filters::{FilterDraft, SearchFilters};
pub(crate) use mutations::ConfirmedChange;
use mutations::MutationTarget;
use search_return::SearchReturn;

#[derive(Clone)]
enum Query {
    Search(String),
    Files(String),
    Saved,
    Mentions,
    Pinned(String),
}

enum SearchAccessUpdate {
    RoomRevoked(String),
    Directory(HashSet<String>),
}

#[derive(Default)]
struct SearchPages {
    retry_page: Option<u32>,
    previous_order: Vec<String>,
    team: Option<String>,
    stop: Option<&'static str>,
    paging_started: bool,
    seen_ids: HashSet<String>,
    visible_rooms: HashSet<String>,
}

impl SearchPages {
    fn complete(&mut self, page: u32, order: Vec<String>, has_more: bool) -> bool {
        self.retry_page = None;
        self.stop = if order.is_empty() {
            (page > 0).then_some("empty")
        } else if page > 0 && self.previous_order == order {
            Some("repeated")
        } else if !has_more {
            Some("unpaged")
        } else {
            None
        };
        self.previous_order = order;
        has_more && self.stop.is_none()
    }
}

#[derive(Default)]
struct ViewState {
    session: Option<u64>,
    query: Option<Query>,
    request: u64,
    read: Option<AbortHandle>,
    saved_revision: u64,
    rows: Vec<Post>,
    file_rows: Vec<FileSearchHit>,
    channel_files: Option<channel_files::ChannelFiles>,
    file_candidates: HashSet<String>,
    // Never reinstate a denied room from a slower page, Back or Open check.
    denied_file_rooms: HashSet<String>,
    message_draft: SharedString,
    file_draft: SharedString,
    saved: HashSet<String>,
    saving: bool,
    editor: Option<MutationTarget>,
    editor_revision: u64,
    editor_check: Option<AbortHandle>,
    mutating: bool,
    loading: bool,
    next_page: u32,
    has_more: bool,
    search: SearchPages,
    search_return: Option<SearchReturn>,
    filters: SearchFilters,
    filter_draft: Option<FilterDraft>,
}

pub struct Actions {
    window: Weak<Postroom>,
    runtime: Handle,
    current_client: Box<dyn Fn() -> Option<(Client, u64)>>,
    open_result: Box<dyn Fn(String)>,
    confirmed: Box<dyn Fn(u64, ConfirmedChange)>,
    report: Box<dyn Fn(u64, String)>,
    state: RefCell<ViewState>,
    model: Rc<VecModel<ActionRow>>,
}

pub fn wire_actions(
    window: &Postroom,
    runtime: Handle,
    current_client: impl Fn() -> Option<(Client, u64)> + 'static,
    open_result: impl Fn(String) + 'static,
    confirmed: impl Fn(u64, ConfirmedChange) + 'static,
    report: impl Fn(u64, String) + 'static,
) -> Rc<Actions> {
    let actions = Rc::new(Actions {
        window: window.as_weak(),
        runtime,
        current_client: Box::new(current_client),
        open_result: Box::new(open_result),
        confirmed: Box::new(confirmed),
        report: Box::new(report),
        state: RefCell::default(),
        model: Rc::new(VecModel::default()),
    });
    let global = window.global::<PostActions>();
    global.set_rows(ModelRc::from(actions.model.clone()));
    let handler = actions.clone();
    global.on_show_search(move || handler.show(None));
    let handler = actions.clone();
    global.on_show_saved(move || handler.show(Some(Query::Saved)));
    let handler = actions.clone();
    global.on_show_mentions(move || handler.show(Some(Query::Mentions)));
    let handler = actions.clone();
    global.on_close(move || {
        if handler.state.borrow().filter_draft.is_some() {
            handler.cancel_filters();
        } else {
            handler.close();
        }
    });
    let handler = actions.clone();
    global.on_open_filters(move || handler.open_filters());
    let handler = actions.clone();
    global.on_cancel_filters(move || handler.cancel_filters());
    let handler = actions.clone();
    global.on_apply_filters(move || handler.apply_filters());
    let handler = actions.clone();
    global.on_select_file_tab(move |files| handler.switch_file_tab(files));
    let handler = actions.clone();
    global.on_toggle_channel_files(move || handler.toggle_channel_files());
    let handler = actions.clone();
    global.on_load_channel_files(move |older| handler.show_channel_file_page(older));
    let handler = actions.clone();
    global.on_clear_search_field(move || {
        if let Some(window) = handler.window.upgrade() {
            let global = window.global::<PostActions>();
            global.set_query("".into());
            global.set_file_unavailable(false);
            global.set_file_input_error(false);
            if !global.get_file_mode() {
                handler.clear_filters();
            }
        }
        handler.clear_search();
    });
    let handler = actions.clone();
    global.on_return_to_results(move || handler.return_to_results());
    let handler = actions.clone();
    global.on_membership_changed(move |room_removed, online, denied| {
        handler.invalidate_membership(room_removed, online, denied.as_str());
    });
    let handler = actions.clone();
    global.on_submit_search(move |terms| handler.search(terms.trim()));
    let handler = actions.clone();
    global.on_search_edited(move |text| {
        if let Some(window) = handler.window.upgrade() {
            let global = window.global::<PostActions>();
            global.set_filter_error("".into());
            global.set_file_input_error(false);
            global.set_file_unavailable(false);
        }
        if matches!(&handler.state.borrow().query, Some(Query::Search(terms) | Query::Files(terms)) if terms != text.trim()) {
            handler.clear_search();
        }
    });
    let handler = actions.clone();
    global.on_search_team_changed(move || {
        if handler.state.borrow().channel_files.is_some() {
            handler.close();
        }
        if let Some(window) = handler.window.upgrade() {
            window
                .global::<PostActions>()
                .set_filters_available(!window.get_selected_team().is_empty());
        }
        {
            let mut state = handler.state.borrow_mut();
            state.file_draft = "".into();
            state.message_draft = "".into();
        }
        if let Some(window) = handler.window.upgrade() {
            let global = window.global::<PostActions>();
            if global.get_file_mode() {
                global.set_query("".into());
                global.set_file_unavailable(false);
                global.set_file_input_error(false);
            }
        }
        handler.clear_filters();
        handler.clear_search();
    });
    let handler = actions.clone();
    global.on_toggle_link_mode(move || handler.toggle_link_mode());
    let handler = actions.clone();
    global.on_load_more(move || handler.load_more());
    let handler = actions.clone();
    global.on_open_result(move |id| handler.open(id.to_string()));
    let handler = actions.clone();
    global.on_set_saved(move |id, saved| handler.save(id.to_string(), saved));
    let handler = actions.clone();
    global.on_save_post(move |id| handler.save(id.to_string(), true));
    let handler = actions.clone();
    global.on_show_pinned(move || {
        if let Some(window) = handler.window.upgrade() {
            let room = window.get_selected_room();
            if !room.is_empty() {
                handler.show(Some(Query::Pinned(room.into())));
            }
        }
    });
    let handler = actions.clone();
    global.on_context_changed(move |room_changed| {
        handler.close_editor();
        if room_changed {
            if let Some(window) = handler.window.upgrade() {
                window
                    .global::<PostActions>()
                    .set_channel_files_available(!window.get_selected_room().is_empty());
            }
            if handler.state.borrow().channel_files.is_some() {
                handler.close();
                return;
            }
        }
        if room_changed
            && handler
                .window
                .upgrade()
                .is_some_and(|window| window.global::<PostActions>().get_pinned_mode())
        {
            handler.close();
        }
    });
    actions.wire_mutations(&global);
    let handler = actions.clone();
    global.on_reload(move || handler.invalidate_live());
    actions
}

impl ViewState {
    fn cancel_read(&mut self) {
        if let Some(read) = self.read.take() {
            read.abort();
        }
        self.request = self.request.wrapping_add(1);
        self.loading = false;
    }

    fn clear_results(&mut self) {
        self.cancel_read();
        self.search_return = None;
        self.rows.clear();
        self.file_rows.clear();
        self.file_candidates.clear();
        self.denied_file_rooms.clear();
        self.has_more = false;
        self.next_page = 0;
        self.search = SearchPages::default();
    }

    fn accept(
        &mut self,
        page: ActionPage,
        saved: Option<HashSet<String>>,
        index: u32,
        revision: u64,
    ) -> bool {
        let mut append_only = index > 0 && matches!(self.query, Some(Query::Search(_)));
        if revision == self.saved_revision
            && let Some(saved) = saved
        {
            append_only &= saved == self.saved;
            self.saved = saved;
        }
        if index == 0 {
            self.rows.clear();
            self.search.seen_ids.clear();
            self.search.visible_rooms.clear();
        }
        self.next_page = index.saturating_add(1);
        self.has_more = if matches!(self.query, Some(Query::Search(_))) {
            for post in page.posts {
                if self.search.seen_ids.insert(post.id.clone()) {
                    self.search.visible_rooms.insert(post.channel_id.clone());
                    self.rows.push(post);
                }
            }
            self.search
                .complete(index, page.search_order, page.has_more)
                && index < u32::MAX
        } else {
            let mut ids: HashSet<_> = self.rows.iter().map(|post| post.id.clone()).collect();
            self.rows.extend(
                page.posts
                    .into_iter()
                    .filter(|post| ids.insert(post.id.clone())),
            );
            page.has_more
        };
        append_only
    }

    fn retain_search_access(&mut self, allowed: &HashSet<String>) -> bool {
        if self.search.visible_rooms.is_subset(allowed) {
            return false;
        }
        self.search
            .visible_rooms
            .retain(|room| allowed.contains(room));
        let previous = self.rows.len();
        self.rows.retain(|post| allowed.contains(&post.channel_id));
        previous != self.rows.len()
    }

    fn revoke_search_room(&mut self, room: &str) -> bool {
        if !self.search.visible_rooms.remove(room) {
            return false;
        }
        self.rows.retain(|post| post.channel_id != room);
        true
    }

    fn fail_search_page(&mut self, page: u32, access_denied: bool) -> bool {
        if access_denied {
            self.clear_results();
        }
        if !matches!(self.query, Some(Query::Search(_) | Query::Files(_))) {
            return false;
        }
        self.search.retry_page = Some(if access_denied { 0 } else { page });
        true
    }

    fn next_request(&self) -> Option<(Query, u32)> {
        if self.loading || self.saving {
            return None;
        }
        let page = self
            .search
            .retry_page
            .or(self.has_more.then_some(self.next_page));
        self.query.clone().zip(page)
    }

    fn accepts_read(&self, generation: u64) -> bool {
        self.request == generation
    }
}

impl Actions {
    pub fn reset(&self) {
        self.close();
        self.close_editor();
        self.close_menus();
        let state = self.state.borrow();
        let (request, editor_revision) = (state.request, state.editor_revision);
        drop(state);
        *self.state.borrow_mut() = ViewState {
            request,
            editor_revision,
            ..Default::default()
        };
        if let Some(window) = self.window.upgrade() {
            let global = window.global::<PostActions>();
            global.set_query("".into());
            global.set_saving(false);
            global.set_mutating(false);
        }
    }

    /// Discard authorization-sensitive snippets before the directory refresh
    /// completes. A delayed response from the previous membership cannot commit.
    fn invalidate_membership(self: &Rc<Self>, room_removed: bool, online: bool, denied: &str) {
        self.cancel_filters();
        self.close_menus();
        if room_removed {
            self.close_editor();
        } else if self.suspend_edit() && online {
            self.recheck_edit();
        }
        if !denied.is_empty() && self.retire_file_room(denied) {
            return;
        }
        let discard = {
            let state = self.state.borrow();
            state.search_return.is_some()
                || state.channel_files.is_some()
                || state.filters.active()
                || matches!(state.query, Some(Query::Files(_)))
        };
        if discard {
            self.close();
            return;
        }
        let (query, generation) = {
            let mut state = self.state.borrow_mut();
            state.clear_results();
            (state.query.clone(), state.request)
        };
        self.model.set_vec(Vec::new());
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let global = window.global::<PostActions>();
        global.set_return_focus_id("".into());
        global.set_has_more(false);
        global.set_searched(false);
        global.set_error_text("".into());
        self.reset_search_feedback(&window);
        let Some(query) = query.filter(|_| global.get_visible()) else {
            global.set_busy(false);
            return;
        };
        global.set_busy(true);
        let actions = self.clone();
        slint::Timer::single_shot(Duration::from_millis(120), move || {
            if actions.state.borrow().accepts_read(generation) {
                actions.fetch(query, 0);
            }
        });
    }

    fn close_menus(&self) {
        if let Some(window) = self.window.upgrade() {
            let global = window.global::<PostActions>();
            global.set_access_revision(global.get_access_revision().wrapping_add(1));
        }
    }

    fn session(&self) -> Option<(Client, u64)> {
        let snapshot = (self.current_client)();
        let generation = snapshot.as_ref().map(|(_, generation)| *generation);
        if self.state.borrow().session != generation {
            self.reset();
            self.state.borrow_mut().session = generation;
        }
        snapshot
    }

    fn close(&self) {
        self.clear_filters();
        let (discarded_return, message_draft) = {
            let mut state = self.state.borrow_mut();
            let discarded = state.search_return.is_some();
            state.clear_results();
            state.query = None;
            state.file_draft = "".into();
            state.channel_files = None;
            (discarded, std::mem::take(&mut state.message_draft))
        };
        self.model.set_vec(Vec::new());
        if let Some(window) = self.window.upgrade() {
            let global = window.global::<PostActions>();
            global.set_visible(false);
            global.set_can_return_to_results(false);
            global.set_checking_return(false);
            global.set_return_focus_id("".into());
            if discarded_return {
                global.set_query("".into());
            } else if global.get_file_mode() {
                global.set_query(message_draft);
            }
            global.set_channel_files_mode(false);
            global.set_channel_file_unavailable(false);
            global.set_file_mode(false);
            global.set_file_unavailable(false);
            global.set_file_input_error(false);
            global.set_pinned_mode(false);
            global.set_mutation_error("".into());
            global.set_error_text("".into());
            global.set_notice("".into());
            global.set_busy(false);
            global.set_has_more(false);
            global.set_searched(false);
            self.reset_search_feedback(&window);
        }
    }

    fn clear_search(&self) {
        if self.state.borrow().search_return.is_some() {
            self.close();
            return;
        }
        let Some(window) = self.window.upgrade() else {
            return;
        };
        {
            let mut state = self.state.borrow_mut();
            if !matches!(state.query, Some(Query::Search(_) | Query::Files(_))) {
                return;
            }
            state.clear_results();
            state.query = None;
        }
        let global = window.global::<PostActions>();
        global.set_return_focus_id("".into());
        global.set_busy(false);
        global.set_searched(false);
        global.set_error_text("".into());
        global.set_notice("".into());
        self.reset_search_feedback(&window);
        self.render(&window);
    }

    fn reset_search_feedback(&self, window: &Postroom) {
        let global = window.global::<PostActions>();
        global.set_search_page_error("".into());
        global.set_retry_search(false);
        global.set_search_page_stop("".into());
    }

    fn show(self: &Rc<Self>, query: Option<Query>) {
        let Some(_) = self.session() else { return };
        self.close();
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let global = window.global::<PostActions>();
        global.set_pinned_mode(matches!(query, Some(Query::Pinned(_))));
        global.set_saved_mode(matches!(query, Some(Query::Saved)));
        global.set_link_mode(false);
        global.set_mentions_mode(matches!(query, Some(Query::Mentions)));
        global.set_filters_available(!window.get_selected_team().is_empty());
        global.set_channel_files_available(!window.get_selected_room().is_empty());
        global.set_visible(true);
        if let Some(query) = query {
            self.fetch(query, 0);
        }
    }

    fn toggle_link_mode(&self) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let global = window.global::<PostActions>();
        if !global.get_visible()
            || global.get_file_mode()
            || global.get_saved_mode()
            || global.get_mentions_mode()
            || global.get_pinned_mode()
        {
            return;
        }
        self.clear_filters();
        {
            let mut state = self.state.borrow_mut();
            state.clear_results();
            state.query = None;
        }
        global.set_return_focus_id("".into());
        self.reset_search_feedback(&window);
        self.render(&window);
        global.set_link_mode(!global.get_link_mode());
        global.set_query("".into());
        global.set_busy(false);
        global.set_searched(false);
        global.set_error_text("".into());
        global.set_notice("".into());
    }

    fn search(self: &Rc<Self>, terms: &str) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let global = window.global::<PostActions>();
        if global.get_saved_mode()
            || global.get_mentions_mode()
            || global.get_pinned_mode()
            || !global.get_visible()
        {
            return;
        }
        if global.get_link_mode() {
            let Some((client, _)) = self.session() else {
                return;
            };
            match client.message_id_from_link(terms) {
                Ok(id) => {
                    self.close();
                    (self.open_result)(id);
                }
                Err(error) => global.set_error_text(error.to_string().into()),
            }
            return;
        }
        if self.state.borrow().filter_draft.is_some() {
            return;
        }
        if global.get_channel_files_mode() {
            return;
        }
        if global.get_file_mode() {
            self.submit_files(&window, terms);
            return;
        }
        if let Err(error) = self.state.borrow().filters.prepare(terms) {
            global.set_filter_error(error.into());
            return;
        }
        global.set_filter_error("".into());
        {
            let mut state = self.state.borrow_mut();
            state.clear_results();
            state.query = None;
        }
        global.set_return_focus_id("".into());
        self.reset_search_feedback(&window);
        self.render(&window);
        global.set_searched(false);
        self.fetch(Query::Search(terms.to_owned()), 0);
    }

    fn load_more(self: &Rc<Self>) {
        let next = self.state.borrow().next_request();
        if let Some((query, page)) = next {
            if let Query::Search(terms) | Query::Files(terms) = &query
                && self.window.upgrade().is_some_and(|window| {
                    terms != window.global::<PostActions>().get_query().trim()
                })
            {
                self.clear_search();
                return;
            }
            self.fetch(query, page);
        }
    }

    fn fetch(self: &Rc<Self>, query: Query, page: u32) {
        if let Query::Files(terms) = query {
            self.fetch_files(terms, page);
            return;
        }
        let Some(fetch) = self.begin_fetch(query, page) else {
            return;
        };
        if slint::spawn_local(fetch).is_err() {
            self.state.borrow_mut().cancel_read();
            if let Some(window) = self.window.upgrade() {
                window.global::<PostActions>().set_busy(false);
                self.fail_page(&window, page, "The message request could not start.", false);
            }
        }
    }

    fn begin_fetch(
        self: &Rc<Self>,
        query: Query,
        page: u32,
    ) -> Option<impl Future<Output = ()> + use<>> {
        let (client, session) = self.session()?;
        let window = self.window.upgrade()?;
        let search_team =
            matches!(&query, Query::Search(_)).then(|| window.get_selected_team().to_string());
        let plan = if let Query::Search(terms) = &query {
            Some(self.state.borrow().filters.prepare(terms).ok()?)
        } else {
            None
        };
        if plan
            .as_ref()
            .and_then(|plan| plan.team.as_ref())
            .is_some_and(|team| Some(team) != search_team.as_ref())
        {
            self.clear_filters();
            self.clear_search();
            return None;
        }
        if search_team.as_ref().is_some_and(|team| {
            self.state
                .borrow()
                .search
                .team
                .as_ref()
                .is_some_and(|current| current != team)
        }) {
            self.clear_search();
            return None;
        }
        let (request, revision, recheck_visible) = {
            let mut state = self.state.borrow_mut();
            state.cancel_read();
            state.loading = true;
            state.query = Some(query.clone());
            state.search.team.clone_from(&search_team);
            state.search.paging_started |= search_team.is_some() && page > 0;
            (state.request, state.saved_revision, !state.rows.is_empty())
        };
        let global = window.global::<PostActions>();
        global.set_busy(true);
        global.set_error_text("".into());
        global.set_search_page_error("".into());

        let (access_updates, mut pending_access) = mpsc::channel(8);
        let task = self.runtime.spawn(async move {
            match query {
                Query::Files(_) => unreachable!("file search uses its own reader"),
                Query::Search(_) => {
                    let plan = plan.expect("search query has a validated plan");
                    let ((mut page, retained), saved) = tokio::join!(
                        client.search_scoped_posts_with_access_updates(
                            &plan.terms,
                            page,
                            recheck_visible,
                            plan.team.as_deref(),
                            plan.offset,
                            |room| {
                                let updates = &access_updates;
                                async move {
                                    let _ =
                                        updates.send(SearchAccessUpdate::RoomRevoked(room)).await;
                                }
                            },
                            |rooms| async {
                                let _ = access_updates
                                    .send(SearchAccessUpdate::Directory(rooms))
                                    .await;
                            },
                        ),
                        client.saved_post_ids(),
                    );
                    if let Ok(page) = &mut page {
                        plan.restrict(page);
                    }
                    (page, saved.ok(), retained)
                }
                Query::Saved => (client.saved_posts(page).await, None, None),
                Query::Pinned(room) => (
                    client.pinned_posts(&room).await.map(|posts| ActionPage {
                        posts,
                        has_more: false,
                        search_order: Vec::new(),
                    }),
                    None,
                    None,
                ),
                Query::Mentions => {
                    let (page, saved) =
                        tokio::join!(client.recent_mentions(page), client.saved_post_ids());
                    (page, saved.ok(), None)
                }
            }
        });
        self.state.borrow_mut().read = Some(task.abort_handle());
        let actions = self.clone();
        Some(async move {
            let mut removed_during_fetch = false;
            while let Some(update) = pending_access.recv().await {
                let Some(window) = actions.read_window(session, request, search_team.as_deref())
                else {
                    task.abort();
                    return;
                };
                let removed = {
                    let mut state = actions.state.borrow_mut();
                    match update {
                        SearchAccessUpdate::RoomRevoked(room) => state.revoke_search_room(&room),
                        SearchAccessUpdate::Directory(rooms) => state.retain_search_access(&rooms),
                    }
                };
                if removed {
                    removed_during_fetch = true;
                    actions.render(&window);
                }
            }
            let result = task.await;
            let Some(window) = actions.read_window(session, request, search_team.as_deref()) else {
                return;
            };
            let global = window.global::<PostActions>();
            {
                let mut state = actions.state.borrow_mut();
                state.read = None;
                state.loading = false;
            }
            global.set_searched(true);
            match result {
                Ok((items, saved, retained)) => {
                    let (removed, first_new) = {
                        let mut state = actions.state.borrow_mut();
                        let removed = retained
                            .as_ref()
                            .is_some_and(|rooms| state.retain_search_access(rooms));
                        (removed, state.rows.len())
                    };
                    match items {
                        Ok(items) => {
                            let append_only = actions
                                .state
                                .borrow_mut()
                                .accept(items, saved, page, revision);
                            actions.reset_search_feedback(&window);
                            if append_only && !removed {
                                actions.render_search_suffix(&window, first_new);
                            } else {
                                actions.render(&window);
                            }
                        }
                        Err(error) => {
                            // Even if the page failed, completed access checks still retire snippets.
                            if removed {
                                actions.render(&window);
                            }
                            let access_denied = matches!(error.status(), Some(401 | 403 | 404));
                            let retry = if (removed || removed_during_fetch) && first_new == 0 {
                                0
                            } else {
                                page
                            };
                            actions.fail_page(&window, retry, &error.to_string(), access_denied);
                        }
                    }
                }
                Err(_) => {
                    if search_team.is_some() && recheck_visible {
                        actions
                            .state
                            .borrow_mut()
                            .retain_search_access(&HashSet::new());
                        actions.render(&window);
                    }
                    actions.fail_page(
                        &window,
                        if search_team.is_some() && recheck_visible {
                            0
                        } else {
                            page
                        },
                        "The message request did not complete.",
                        false,
                    );
                }
            }
            global.set_busy(false);
        })
    }

    fn read_window(&self, session: u64, request: u64, team: Option<&str>) -> Option<Postroom> {
        if self.session().is_none_or(|(_, current)| current != session)
            || !self.state.borrow().accepts_read(request)
        {
            return None;
        }
        let window = self.window.upgrade()?;
        if team.is_some_and(|team| team != window.get_selected_team().as_str()) {
            self.clear_search();
            return None;
        }
        Some(window)
    }

    fn fail_page(&self, window: &Postroom, page: u32, error: &str, access_denied: bool) {
        let global = window.global::<PostActions>();
        if self
            .state
            .borrow_mut()
            .fail_search_page(page, access_denied)
        {
            global.set_search_page_error(error.into());
            global.set_retry_search(true);
        } else {
            global.set_error_text(error.into());
        }
        if access_denied {
            self.render(window);
        }
    }

    fn open(self: &Rc<Self>, id: String) {
        if self.session().is_none() {
            return;
        }
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let global = window.global::<PostActions>();
        if global.get_channel_files_mode() {
            self.open_channel_file(&id);
            return;
        }
        if global.get_file_mode() {
            self.open_file(&id);
            return;
        }
        let is_search = {
            let state = self.state.borrow();
            if !global.get_visible() || !state.rows.iter().any(|post| post.id == id) {
                return;
            }
            if let Some(Query::Search(terms)) = &state.query {
                if global.get_busy()
                    || state.search.team.as_deref() != Some(window.get_selected_team().as_str())
                    || terms != global.get_query().trim()
                {
                    return;
                }
                true
            } else {
                false
            }
        };
        if is_search {
            self.park_search(&window, &id);
        } else {
            self.close();
        }
        (self.open_result)(id);
    }

    pub fn invalidate_live(self: &Rc<Self>) {
        if let Some(window) = self.window.upgrade()
            && self.invalidate_channel_files(&window)
        {
            return;
        }
        if self.state.borrow().search_return.is_some() {
            if self.state.borrow().loading {
                self.invalidate_pending_return();
            }
            return;
        }
        let file_search = matches!(self.state.borrow().query, Some(Query::Files(_)));
        if file_search {
            self.clear_search();
            return;
        }
        let (query, request) = {
            let mut state = self.state.borrow_mut();
            // Keep an already scheduled refresh so a stream of edits cannot postpone it.
            if state.loading && state.read.is_none() {
                return;
            }
            let Some(query) = state.query.clone() else {
                return;
            };
            if matches!(query, Query::Search(_))
                && (state.search.paging_started
                    || state.search.retry_page.is_some()
                    || state.loading)
            {
                // Live post changes must not replace a user's offset-paged result window
                // or skip a failed page. Membership invalidation clears it separately.
                return;
            }
            state.cancel_read();
            state.loading = true;
            (query, state.request)
        };
        if let Some(window) = self.window.upgrade() {
            window.global::<PostActions>().set_busy(true);
        }
        let actions = self.clone();
        slint::Timer::single_shot(Duration::from_millis(180), move || {
            if actions.state.borrow().accepts_read(request) {
                actions.fetch(query, 0);
            }
        });
    }

    fn save(self: &Rc<Self>, id: String, saved: bool) {
        let Some((client, session)) = self.session() else {
            return;
        };
        let Some(window) = self.window.upgrade() else {
            return;
        };
        {
            let mut state = self.state.borrow_mut();
            if state.saving {
                return;
            }
            state.saving = true;
        }
        let global = window.global::<PostActions>();
        global.set_saving(true);
        global.set_notice("".into());
        global.set_error_text("".into());
        let task = self.runtime.spawn(async move {
            let outcome = client.set_post_saved(&id, saved).await;
            (id, outcome)
        });
        let actions = self.clone();
        if slint::spawn_local(async move {
            let result = task.await;
            if actions
                .session()
                .is_none_or(|(_, current)| current != session)
            {
                return;
            }
            let Some(window) = actions.window.upgrade() else {
                return;
            };
            let global = window.global::<PostActions>();
            actions.state.borrow_mut().saving = false;
            global.set_saving(false);
            match result {
                Ok((id, Ok(()))) => {
                    let saved_view = global.get_visible() && global.get_saved_mode();
                    let mut removed_row = None;
                    let reload = {
                        let mut state = actions.state.borrow_mut();
                        state.saved_revision = state.saved_revision.wrapping_add(1);
                        if saved {
                            state.saved.insert(id);
                        } else {
                            state.saved.remove(&id);
                            if saved_view {
                                removed_row = state.rows.iter().position(|post| post.id == id);
                                if let Some(index) = removed_row {
                                    state.rows.remove(index);
                                    // Revisit the last page after a deletion shifts server offsets.
                                    state.next_page = state.next_page.saturating_sub(1);
                                }
                            }
                        }
                        if saved_view {
                            let interrupted = state.loading;
                            state.cancel_read();
                            saved || (interrupted && state.rows.is_empty())
                        } else {
                            false
                        }
                    };
                    if let Some(index) = removed_row {
                        actions.model.remove(index);
                    }
                    if saved_view {
                        global.set_busy(false);
                    }
                    let notice = if saved {
                        "Message saved."
                    } else {
                        "Message removed from Saved."
                    };
                    global.set_notice(notice.into());
                    if !global.get_visible() {
                        window.set_status_text(notice.into());
                    }
                    actions.render(&window);
                    if reload {
                        actions.fetch(Query::Saved, 0);
                    }
                }
                Ok((_, Err(error))) => actions.save_error(&window, &error.to_string()),
                Err(_) => {
                    actions.save_error(&window, "The saved-message request did not complete.")
                }
            }
        })
        .is_err()
        {
            self.state.borrow_mut().saving = false;
            global.set_saving(false);
            self.save_error(&window, "The saved-message request could not start.");
        }
    }

    fn save_error(&self, window: &Postroom, message: &str) {
        let global = window.global::<PostActions>();
        if global.get_visible() {
            global.set_error_text(message.into());
        } else {
            window.set_error_text(message.into());
        }
    }

    fn render_search_suffix(&self, window: &Postroom, first_new: usize) {
        if self.model.row_count() != first_new {
            self.render(window);
            return;
        }
        let state = self.state.borrow();
        let suffix = result_rows(window, &state.rows[first_new..], &state.saved, false);
        let has_more = state.has_more;
        let stop = state.search.stop.unwrap_or_default();
        drop(state);
        for row in suffix {
            self.model.push(row);
        }
        let global = window.global::<PostActions>();
        global.set_has_more(has_more);
        global.set_search_page_stop(stop.into());
    }

    fn render(&self, window: &Postroom) {
        let global = window.global::<PostActions>();
        let state = self.state.borrow();
        if state.search_return.is_some() {
            return;
        }
        let saved_view = global.get_saved_mode();
        let rows = if global.get_file_mode() {
            if state.loading || state.search.retry_page.is_some() {
                Vec::new()
            } else {
                file_search::file_rows(window, &state.file_rows)
            }
        } else {
            result_rows(window, &state.rows, &state.saved, saved_view)
        };
        let has_more = state.has_more;
        let search_stop = state.search.stop.unwrap_or_default();
        drop(state);
        let existing = self.model.row_count();
        let same_prefix = existing <= rows.len()
            && rows.iter().take(existing).enumerate().all(|(index, row)| {
                self.model
                    .row_data(index)
                    .is_some_and(|current| current.id == row.id)
            });
        if same_prefix {
            for (index, row) in rows.into_iter().enumerate() {
                if index >= existing {
                    self.model.push(row);
                } else if self.model.row_data(index).as_ref() != Some(&row) {
                    self.model.set_row_data(index, row);
                }
            }
        } else {
            self.model.set_vec(rows);
        }
        global.set_has_more(has_more);
        global.set_search_page_stop(search_stop.into());
    }
}

// Use the full joined directory, independent of sidebar search and filters.
// A saved result from another team can have no matching local label.
fn label_rooms(window: &Postroom, rows: &mut [ActionRow]) {
    let mut labels: HashMap<SharedString, _> = rows
        .iter()
        .map(|row| (row.channel_id.clone(), (SharedString::default(), false)))
        .collect();
    if labels.is_empty() {
        return;
    }
    for room in window.get_rooms().iter() {
        if let Some(label) = labels.get_mut(&room.id) {
            *label = (room.name, room.direct);
        }
    }
    for row in rows {
        (row.room, row.direct) = labels[&row.channel_id].clone();
    }
}

pub(super) fn refresh_result_rooms(window: &Postroom) {
    let model = window.global::<PostActions>().get_rows();
    let Some(model) = model.as_any().downcast_ref::<VecModel<ActionRow>>() else {
        return;
    };
    let mut rows: Vec<_> = model.iter().collect();
    label_rooms(window, &mut rows);
    for (index, row) in rows.into_iter().enumerate() {
        if model
            .row_data(index)
            .is_some_and(|old| old.room != row.room || old.direct != row.direct)
        {
            model.set_row_data(index, row);
        }
    }
}

fn result_rows(
    window: &Postroom,
    posts: &[Post],
    saved: &HashSet<String>,
    saved_view: bool,
) -> Vec<ActionRow> {
    let mut rows: Vec<_> = posts
        .iter()
        .map(|post| action_row(post, saved_view || saved.contains(&post.id)))
        .collect();
    label_rooms(window, &mut rows);
    rows
}

fn action_row(post: &Post, saved: bool) -> ActionRow {
    use chrono::{DateTime, Datelike, Local, Timelike};
    let time = (post.created_at > 0)
        .then(|| DateTime::from_timestamp_millis(post.created_at))
        .flatten()
        .map(|stamp| stamp.with_timezone(&Local));
    ActionRow {
        id: post.id.as_str().into(),
        channel_id: post.channel_id.as_str().into(),
        author: post.author.as_str().into(),
        body: snippet(&post.body).into(),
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
        file_count: post.files.len() as i32,
        filename: post
            .files
            .first()
            .map(|file| file.name.as_str().into())
            .unwrap_or_default(),
        thread_reply: !post.root_id.is_empty(),
        saved,
        ..Default::default()
    }
}

fn snippet(body: &str) -> String {
    let body = body.trim();
    let mut characters = body.chars();
    let mut snippet: String = characters.by_ref().take(260).collect();
    if characters.next().is_some() {
        snippet.push('…');
    }
    snippet
}

#[cfg(test)]
mod tests {
    use super::{Query, ViewState};

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for visible search result controls"]
    fn results_show_authorized_room_date_and_file_without_replacing_actions() {
        use crate::{AppearanceSettings, PostActions, Postroom, RoomRow};
        use chrono::{Local, TimeZone};
        use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
        use slint::{ComponentHandle, Model, ModelRc, VecModel};
        use std::time::Duration;

        i_slint_backend_testing::init_no_event_loop();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let ui = Postroom::new().unwrap();
        ui.window().set_size(slint::PhysicalSize::new(640, 500));
        ui.set_signed_in(true);
        ui.set_selected_team("team".into());
        ui.set_selected_room("other".into());
        let actions = super::wire_actions(
            &ui,
            runtime.handle().clone(),
            || None,
            |_| {},
            |_, _| {},
            |_, _| {},
        );
        let room = |id: &str, name: &str, direct: bool| RoomRow {
            id: id.into(),
            name: name.into(),
            direct,
            ..Default::default()
        };
        ui.set_rooms(ModelRc::new(VecModel::from(vec![
            room("room", "product", false),
            room("direct", "Мария", true),
        ])));
        ui.set_room_query("filters do not determine the destination".into());
        let mut page = search_fixture_page(&["first", "second"], true);
        for p in &mut page.posts {
            p.created_at = Local
                .with_ymd_and_hms(2025, 12, 5, 13, 8, 0)
                .single()
                .unwrap()
                .timestamp_millis();
        }
        page.posts[1].channel_id = "direct".into();
        page.posts[1].root_id = "parent".into();
        page.posts[1].body.clear();
        let info = mm_client::FileInfo {
            id: "file".into(),
            name: "Карта.pdf".into(),
            mime_type: None,
            size: None,
        };
        page.posts[1].files.push(info.clone());
        let panel = ui.global::<PostActions>();
        ui.show().unwrap();
        let frame = || mock_elapsed_time(Duration::from_millis(45));
        frame();
        {
            let mut state = actions.state.borrow_mut();
            state.query = Some(Query::Search("match".into()));
            state.accept(page, None, 0, 0);
        }
        panel.set_visible(true);
        panel.set_searched(true);
        actions.render(&ui);
        let found = |label: &str| {
            ElementHandle::find_by_accessible_label(&ui, label)
                .next()
                .is_some()
        };
        for (lang, theme, dm, clock, filename, opener) in [
            (
                "en",
                "light",
                "DM · Мария",
                "Dec 5, 2025 · 13:08",
                "File · Карта.pdf",
                "Open original by Author",
            ),
            (
                "ru",
                "dark",
                "ЛС · Мария",
                "5 дек., 2025 · 13:08",
                "Файл · Карта.pdf",
                "Открыть сообщение от Author",
            ),
        ] {
            slint::select_bundled_translation(lang).unwrap();
            ui.global::<AppearanceSettings>().set_theme(theme.into());
            frame();
            frame();
            assert!(found("#product"));
            assert!(found(dm), "{dm}");
            assert!(found(clock), "{clock}");
            assert!(found(filename), "{filename}");
            let open = ElementHandle::find_by_accessible_label(&ui, opener)
                .filter(|e| e.accessible_role() == Some(AccessibleRole::Button))
                .nth(1)
                .unwrap();
            let description = open.accessible_description().unwrap();
            assert!(description.contains(dm) && description.contains(clock));
        }
        let model = panel.get_rows();
        ui.set_rooms(ModelRc::new(VecModel::from(vec![room(
            "room", "maps", false,
        )])));
        super::refresh_result_rooms(&ui);
        frame();
        assert!(found("#maps") && !found("#product") && !found("ЛС · Мария"));
        assert!(model.row_data(1).unwrap().room.is_empty());
        assert_eq!(model.row_data(0).unwrap().id, "first");
        {
            let mut state = actions.state.borrow_mut();
            state.rows[1].files.push(info);
        }
        actions.render(&ui);
        frame();
        assert!(found("2 вложения"));
        actions.invalidate_membership(true, true, "");
        assert_eq!(model.row_count(), 0);
        assert!(!found("#maps"));
        ui.hide().unwrap();
    }

    #[test]
    fn search_retry_keeps_the_page_and_merges_overlap_in_server_order() {
        let mut view = ViewState {
            query: Some(Query::Search("exact terms".into())),
            ..Default::default()
        };
        view.accept(search_fixture_page(&["a", "b"], true), None, 0, 0);
        let generation = view.request;
        assert!(view.fail_search_page(1, false));
        let (query, retry) = view.next_request().unwrap();
        assert!(matches!(query, Query::Search(ref term) if term == "exact terms"));
        assert_eq!(retry, 1);
        assert_eq!(search_ids(&view), ["a", "b"]);
        assert_eq!(view.request, generation);

        view.accept(
            search_fixture_page(&["b", "c", "c", "d"], true),
            None,
            retry,
            0,
        );
        assert_eq!(search_ids(&view), ["a", "b", "c", "d"]);
        assert!(view.search.retry_page.is_none());
        assert_eq!(view.next_request().unwrap().1, 2);

        view.accept(search_fixture_page(&["b", "c", "c", "d"], true), None, 2, 0);
        assert_eq!(search_ids(&view), ["a", "b", "c", "d"]);
        assert!(view.next_request().is_none());
        assert_eq!(view.search.stop, Some("repeated"));

        // An access error, unlike a transient error, retires old rows and requests.
        assert!(view.fail_search_page(2, true));
        assert!(view.rows.is_empty());
        assert!(!view.accepts_read(generation));
        assert_eq!(view.next_request().unwrap().1, 0);
    }

    #[test]
    fn refreshing_the_same_first_page_keeps_the_search_continuation() {
        let mut state = ViewState {
            query: Some(Query::Search("fixture".into())),
            ..Default::default()
        };
        for _ in 0..2 {
            state.accept(search_fixture_page(&["one", "two"], true), None, 0, 0);
            assert_eq!(search_ids(&state), ["one", "two"]);
            assert_eq!(state.search.stop, None);
            assert_eq!(state.next_request().unwrap().1, 1);
        }
        // Only an actual continuation can repeat the preceding page.
        state.accept(search_fixture_page(&["one", "two"], true), None, 1, 0);
        assert_eq!(state.search.stop, Some("repeated"));
        assert!(state.next_request().is_none());
    }

    #[test]
    fn new_access_snapshot_evicts_all_old_rows_for_revoked_rooms_and_keeps_paging() {
        let mut view = ViewState {
            query: Some(Query::Search("fixture".into())),
            ..Default::default()
        };
        let mut first = search_fixture_page(&["a0", "c0", "a1", "d0"], true);
        for (post, room) in first.posts.iter_mut().zip(["a", "c", "a", "d"]) {
            post.channel_id = room.into();
        }
        view.accept(first, None, 0, 0);
        let previous_request = view.request;
        assert!(view.retain_search_access(&std::collections::HashSet::from(["c".into()])));
        assert_eq!(search_ids(&view), ["c0"]);
        assert_eq!(view.request, previous_request);

        // Failed checks in another room must not bring A and D back on Retry.
        assert!(view.fail_search_page(1, false));
        assert_eq!(view.next_request().unwrap().1, 1);
        assert_eq!(search_ids(&view), ["c0"]);

        let mut second = search_fixture_page(&["c1"], true);
        second.posts[0].channel_id = "c".into();
        assert!(view.accept(second, None, 1, 0));
        assert_eq!(search_ids(&view), ["c0", "c1"]);
        assert_eq!(view.next_request().unwrap().1, 2);
        assert!(!view.retain_search_access(&std::collections::HashSet::from(["c".into()])));
    }

    #[test]
    fn legacy_unpaged_results_and_empty_continuations_are_kept() {
        let mut view = ViewState {
            query: Some(Query::Search("fixture".into())),
            ..Default::default()
        };
        view.accept(search_fixture_page(&["a", "b"], false), None, 0, 0);
        assert_eq!(view.search.stop, Some("unpaged"));
        assert_eq!(search_ids(&view), ["a", "b"]);
        assert!(view.next_request().is_none());

        view.clear_results();
        view.accept(search_fixture_page(&["a"], true), None, 0, 0);
        view.accept(search_fixture_page(&[], false), None, 1, 0);
        assert_eq!(view.search.stop, Some("empty"));
        assert_eq!(search_ids(&view), ["a"]);
    }

    fn search_fixture_page(ids: &[&str], has_more: bool) -> mm_client::ActionPage {
        mm_client::ActionPage {
            search_order: ids.iter().map(|id| (*id).to_owned()).collect(),
            posts: ids
                .iter()
                .map(|&id| mm_client::Post {
                    id: id.into(),
                    channel_id: "room".into(),
                    root_id: String::new(),
                    user_id: "author".into(),
                    author: "Author".into(),
                    body: "Result".into(),
                    created_at: 0,
                    edited_at: 0,
                    pinned: false,
                    system: false,
                    reply_count: 0,
                    pending_id: String::new(),
                    files: vec![],
                    reactions: vec![],
                })
                .collect(),
            has_more,
        }
    }

    fn search_ids(view: &ViewState) -> Vec<&str> {
        view.rows.iter().map(|post| post.id.as_str()).collect()
    }

    #[test]
    fn editing_query_or_switching_team_retires_paging_without_changing_the_text() {
        use super::wire_actions;
        use crate::{PostActions, Postroom};
        use slint::{ComponentHandle, Model};

        i_slint_backend_testing::init_no_event_loop();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let ui = Postroom::new().unwrap();
        let actions = wire_actions(
            &ui,
            runtime.handle().clone(),
            || None,
            |_| panic!("stale result opened"),
            |_, _| {},
            |_, _| {},
        );
        let global = ui.global::<PostActions>();
        for change_team in [false, true] {
            actions.state.borrow_mut().query = Some(Query::Search("original".into()));
            actions
                .state
                .borrow_mut()
                .accept(search_fixture_page(&["old"], true), None, 0, 0);
            let stale = actions.state.borrow().request;
            actions.render(&ui);
            global.set_query(
                if change_team {
                    "original"
                } else {
                    "  Newly edited  "
                }
                .into(),
            );
            if change_team {
                global.invoke_search_team_changed();
            } else {
                global.invoke_search_edited(global.get_query());
            }
            assert_eq!(global.get_rows().row_count(), 0);
            assert!(!actions.state.borrow().accepts_read(stale));
            assert!(actions.state.borrow().next_request().is_none());
            assert_eq!(
                global.get_query(),
                if change_team {
                    "original"
                } else {
                    "  Newly edited  "
                }
            );
        }
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for the search field and clear action"]
    fn clearing_the_search_field_retires_results_and_returns_focus_in_both_modes() {
        use crate::{AppearanceSettings, PostActions, Postroom};
        use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
        use slint::{ComponentHandle, Model, platform::WindowEvent};
        use std::{cell::RefCell, rc::Rc, time::Duration};

        i_slint_backend_testing::init_no_event_loop();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let ui = Postroom::new().unwrap();
        ui.window().set_size(slint::PhysicalSize::new(640, 500));
        ui.show().unwrap();
        ui.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        ui.set_signed_in(true);
        ui.set_selected_room("current".into());
        ui.set_draft("keep me".into());
        let actions = super::wire_actions(
            &ui,
            runtime.handle().clone(),
            || None,
            |_| panic!("no result should open"),
            |_, _| {},
            |_, _| {},
        );
        let panel = ui.global::<PostActions>();
        let submits = Rc::new(RefCell::new(Vec::new()));
        let log = submits.clone();
        panel.on_submit_search(move |text| log.borrow_mut().push(text.to_string()));
        let button = |name: &str| {
            ElementHandle::find_by_accessible_label(&ui, name)
                .find(|item| item.accessible_role() == Some(AccessibleRole::Button))
        };
        let frame = || mock_elapsed_time(Duration::from_millis(32));
        let key = |text: &str| {
            ui.window()
                .dispatch_event(WindowEvent::KeyPressed { text: text.into() });
            ui.window()
                .dispatch_event(WindowEvent::KeyReleased { text: text.into() });
            frame();
        };
        for (lang, theme, clear, link) in [
            ("en", "light", "Clear search field", "Open a message link"),
            (
                "ru",
                "dark",
                "Очистить поле поиска",
                "Перейти по ссылке на сообщение",
            ),
        ] {
            slint::select_bundled_translation(lang).unwrap();
            ui.global::<AppearanceSettings>().set_theme(theme.into());
            panel.set_visible(true);
            frame();
            frame();
            assert!(button(clear).is_none());
            for ch in ["ш", "а", "г"] {
                key(ch);
            }
            assert_eq!(panel.get_query(), "шаг");
            actions.state.borrow_mut().query = Some(Query::Search("шаг".into()));
            actions
                .state
                .borrow_mut()
                .accept(search_fixture_page(&["old"], true), None, 0, 0);
            actions.render(&ui);
            frame();
            assert_eq!(panel.get_rows().row_count(), 1);
            let request = actions.state.borrow().request;
            button(clear)
                .expect("clear action")
                .invoke_accessible_default_action();
            frame();
            assert!(panel.get_query().is_empty());
            assert!(button(clear).is_none());
            assert_eq!(panel.get_rows().row_count(), 0);
            assert!(!actions.state.borrow().accepts_read(request));
            key("z");
            key("\n");
            assert_eq!(submits.take(), ["z"]);
            button(link).unwrap().invoke_accessible_default_action();
            frame();
            assert!(panel.get_link_mode());
            assert!(panel.get_query().is_empty());
            key("a");
            button(clear)
                .unwrap()
                .mock_single_click(slint::platform::PointerEventButton::Left);
            frame();
            assert!(panel.get_query().is_empty());
            key("b");
            key("\n");
            assert_eq!(submits.take(), ["b"]);
            assert_eq!(ui.get_draft(), "keep me");
            panel.invoke_toggle_link_mode();
            panel.invoke_close();
            frame();
        }
        slint::select_bundled_translation("en").unwrap();
        ui.hide().unwrap();
    }

    #[test]
    fn search_tab_wrap_does_not_edit_the_composer() {
        use crate::{PostActions, Postroom};
        use i_slint_backend_testing::{init_no_event_loop, mock_elapsed_time};
        use slint::{ComponentHandle, platform::WindowEvent};
        use std::time::Duration;

        init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.window().set_size(slint::PhysicalSize::new(1180, 720));
        ui.show().unwrap();
        ui.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        ui.set_signed_in(true);
        ui.set_selected_room("fixture-room".into());
        let actions = ui.global::<PostActions>();
        let window = ui.as_weak();
        actions.on_close(move || {
            window.unwrap().global::<PostActions>().set_visible(false);
        });
        actions.set_visible(true);
        let frame = || mock_elapsed_time(Duration::from_millis(32));
        let press = |key: &str| {
            ui.window()
                .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
            ui.window()
                .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
            frame();
        };
        frame();
        frame();
        for reverse in [false, true] {
            let before = actions.get_query().len();
            for _ in 0..16 {
                // Physical Shift + Tab, not Qt's synthetic Backtab code.
                // The latter isn't recognized consistently by every style.
                if reverse {
                    ui.window().dispatch_event(WindowEvent::KeyPressed {
                        text: "\u{10}".into(),
                    });
                }
                press("\t");
                if reverse {
                    ui.window().dispatch_event(WindowEvent::KeyReleased {
                        text: "\u{10}".into(),
                    });
                }
                press("q");
                assert!(
                    ui.get_draft().is_empty(),
                    "Tab entered the channel composer"
                );
            }
            // Verify the headless test exercised a real focus target rather
            // than a disabled window. The packaged AT-SPI test checks every
            // focus transition and wrap direction, not just draft isolation.
            if !reverse {
                assert!(actions.get_query().len() > before);
            }
        }
        press("\u{1b}");
        assert!(!actions.get_visible());
        ui.hide().unwrap();
    }

    #[test]
    fn message_mutation_keyboard_stays_out_of_both_composers() {
        use crate::{PostActions, Postroom};
        use i_slint_backend_testing::{init_no_event_loop, mock_elapsed_time};
        use slint::{ComponentHandle, platform::WindowEvent};
        use std::cell::Cell;
        use std::rc::Rc;
        use std::time::Duration;

        init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.window().set_size(slint::PhysicalSize::new(1180, 720));
        ui.show().unwrap();
        ui.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        ui.set_signed_in(true);
        ui.set_selected_room("fixture-room".into());
        ui.set_thread_root("fixture-root".into());
        ui.set_draft("channel draft".into());
        ui.set_reply_draft("thread draft".into());

        let actions = ui.global::<PostActions>();
        let weak = ui.as_weak();
        actions.on_cancel_mutation(move || {
            weak.unwrap()
                .global::<PostActions>()
                .set_mutation_mode("".into());
        });
        let confirms = Rc::new(Cell::new(0));
        let count = confirms.clone();
        actions.on_confirm_mutation(move || count.set(count.get() + 1));
        let frame = || mock_elapsed_time(Duration::from_millis(32));
        let press = |key: &str| {
            ui.window()
                .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
            ui.window()
                .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
            frame();
        };

        actions.set_edit_text("original".into());
        actions.set_mutation_mode("edit".into());
        frame();
        frame();
        press("q");
        press("\n");
        assert!(actions.get_edit_text().contains('q'));
        assert_eq!(confirms.get(), 0);
        press("\u{1b}");
        assert!(actions.get_mutation_mode().is_empty());

        actions.set_mutation_mode("delete".into());
        frame();
        frame();
        press("\n"); // The initial focus is Cancel.
        assert!(actions.get_mutation_mode().is_empty());
        assert_eq!(confirms.get(), 0);

        actions.set_mutation_mode("delete".into());
        frame();
        frame();
        press("\t");
        press("\n");
        assert_eq!(confirms.get(), 1);
        assert_eq!(ui.get_draft(), "channel draft");
        assert_eq!(ui.get_reply_draft(), "thread draft");
        ui.hide().unwrap();
    }

    #[test]
    fn render_fences_visible_results_and_message_controls_when_access_changes() {
        use super::wire_actions;
        use crate::controller::{Navigation, RoomLine, Snapshot, Visibility};
        use crate::{ActionRow, PostActions, Postroom, Ui, render};
        use i_slint_backend_testing::init_no_event_loop;
        use slint::{ComponentHandle, Model};
        use std::sync::{Arc, atomic::Ordering};

        init_no_event_loop();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let ui = Postroom::new().unwrap();
        let state = Ui::default();
        let navigation = Navigation::default();
        let visibility = Visibility::default();
        let actions = wire_actions(
            &ui,
            runtime.handle().clone(),
            || None,
            |_| {},
            |_, _| {},
            |_, _| {},
        );
        let global = ui.global::<PostActions>();
        let private_room = RoomLine {
            id: "private".into(),
            name: "Private".into(),
            detail: String::new(),
            unread: 0,
            mentions: 0,
            last_post_at: 0,
            direct: false,
        };

        for (index, query) in [
            Query::Search("fixture".into()),
            Query::Saved,
            Query::Mentions,
            Query::Pinned("private".into()),
        ]
        .into_iter()
        .enumerate()
        {
            let mut before = Snapshot {
                signed_in: true,
                epoch: 1,
                rooms: vec![private_room.clone()],
                ..Snapshot::default()
            };
            before.selection.room(Some("private".into()));
            *state.lock().unwrap() = Default::default();
            navigation.store(0, Ordering::Release);
            let published = Arc::new(before.clone());
            render(
                &ui,
                &state,
                &navigation,
                &visibility,
                Arc::clone(&published),
            );
            assert!(Arc::ptr_eq(&state.lock().unwrap().view, &published));
            let read = runtime.spawn(std::future::pending::<()>());
            let request = {
                let mut state = actions.state.borrow_mut();
                state.query = Some(query);
                state.read = Some(read.abort_handle());
                state.request
            };
            actions.model.push(ActionRow {
                id: "post".into(),
                body: "Private fragment".into(),
                ..ActionRow::default()
            });
            global.set_visible(true);
            global.set_mutation_mode("edit".into());
            global.set_edit_text("Private message".into());
            let before_menu = global.get_access_revision();

            if index == 0 {
                before.rooms.clear(); // REST directory removed this room.
            } else {
                before.membership_revision += 1; // Live event arrived ahead of the directory.
                navigation.store(1, Ordering::Release); // A newer navigation is in flight.
            }
            let changed = Arc::new(before);
            render(&ui, &state, &navigation, &visibility, Arc::clone(&changed));
            let expected = if index == 0 { &changed } else { &published };
            assert!(Arc::ptr_eq(&state.lock().unwrap().view, expected));

            assert_eq!(global.get_rows().row_count(), 0);
            assert!(global.get_edit_text().is_empty());
            assert!(global.get_mutation_mode().is_empty());
            assert_ne!(global.get_access_revision(), before_menu);
            assert!(!actions.state.borrow().accepts_read(request));
            assert!(runtime.block_on(read).unwrap_err().is_cancelled());
        }
    }

    #[tokio::test]
    async fn membership_change_rejects_a_delayed_page_and_restarts_the_same_query() {
        let read = tokio::spawn(std::future::pending::<()>());
        let mut pending = ViewState {
            query: Some(Query::Search("previous search".into())),
            request: 12,
            read: Some(read.abort_handle()),
            next_page: 2,
            has_more: true,
            loading: true,
            ..Default::default()
        };
        pending.clear_results();
        assert!(read.await.unwrap_err().is_cancelled());
        assert!(!pending.accepts_read(12));
        assert!(pending.rows.is_empty());
        assert!(!pending.has_more);
        assert_eq!(pending.next_page, 0);
        assert!(
            matches!(pending.query, Some(Query::Search(ref term)) if term == "previous search")
        );
    }
}
