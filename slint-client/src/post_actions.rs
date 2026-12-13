use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use mm_client::{ActionPage, Client, Post};
use slint::{ComponentHandle, Model, ModelRc, VecModel, Weak};
use tokio::{runtime::Handle, task::AbortHandle};

use crate::{ActionRow, PostActions, Postroom};

mod mutations;
pub(crate) use mutations::ConfirmedChange;
use mutations::MutationTarget;

#[derive(Clone)]
enum Query {
    Search(String),
    Saved,
    Mentions,
    Pinned(String),
}

#[derive(Default)]
struct ViewState {
    session: Option<u64>,
    query: Option<Query>,
    request: u64,
    read: Option<AbortHandle>,
    saved_revision: u64,
    rows: Vec<Post>,
    saved: HashSet<String>,
    saving: bool,
    editor: Option<MutationTarget>,
    editor_revision: u64,
    editor_check: Option<AbortHandle>,
    mutating: bool,
    loading: bool,
    next_page: u32,
    has_more: bool,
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
    global.on_close(move || handler.close());
    let handler = actions.clone();
    global.on_membership_changed(move |room_removed, online| {
        handler.invalidate_membership(room_removed, online);
    });
    let handler = actions.clone();
    global.on_submit_search(move |terms| handler.search(terms.trim()));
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
        self.rows.clear();
        self.has_more = false;
        self.next_page = 0;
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
    fn invalidate_membership(self: &Rc<Self>, room_removed: bool, online: bool) {
        self.close_menus();
        if room_removed {
            self.close_editor();
        } else if self.suspend_edit() && online {
            self.recheck_edit();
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
        global.set_has_more(false);
        global.set_searched(false);
        global.set_error_text("".into());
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
        {
            let mut state = self.state.borrow_mut();
            state.clear_results();
            state.query = None;
        }
        self.model.set_vec(Vec::new());
        if let Some(window) = self.window.upgrade() {
            let global = window.global::<PostActions>();
            global.set_visible(false);
            global.set_pinned_mode(false);
            global.set_mutation_error("".into());
            global.set_error_text("".into());
            global.set_notice("".into());
            global.set_busy(false);
            global.set_has_more(false);
            global.set_searched(false);
        }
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
            || global.get_saved_mode()
            || global.get_mentions_mode()
            || global.get_pinned_mode()
        {
            return;
        }
        {
            let mut state = self.state.borrow_mut();
            state.clear_results();
            state.query = None;
        }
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
        {
            let mut state = self.state.borrow_mut();
            state.clear_results();
            state.query = None;
        }
        self.render(&window);
        if terms.is_empty() {
            global.set_busy(false);
            global.set_error_text("Enter a message search.".into());
            return;
        }
        self.fetch(Query::Search(terms.to_owned()), 0);
    }

    fn load_more(self: &Rc<Self>) {
        let next = {
            let state = self.state.borrow();
            if state.loading || !state.has_more {
                return;
            }
            state.query.clone().map(|query| (query, state.next_page))
        };
        if let Some((query, page)) = next {
            self.fetch(query, page);
        }
    }

    fn fetch(self: &Rc<Self>, query: Query, page: u32) {
        let Some((client, session)) = self.session() else {
            return;
        };
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let (request, revision) = {
            let mut state = self.state.borrow_mut();
            state.cancel_read();
            state.loading = true;
            state.query = Some(query.clone());
            (state.request, state.saved_revision)
        };
        let global = window.global::<PostActions>();
        global.set_busy(true);
        global.set_error_text("".into());

        let task = self.runtime.spawn(async move {
            match query {
                Query::Search(terms) => {
                    let (page, saved) =
                        tokio::join!(client.search_posts(&terms, page), client.saved_post_ids(),);
                    (page, saved.ok())
                }
                Query::Saved => (client.saved_posts(page).await, None),
                Query::Pinned(room) => (
                    client.pinned_posts(&room).await.map(|posts| ActionPage {
                        posts,
                        has_more: false,
                    }),
                    None,
                ),
                Query::Mentions => {
                    let (page, saved) =
                        tokio::join!(client.recent_mentions(page), client.saved_post_ids());
                    (page, saved.ok())
                }
            }
        });
        self.state.borrow_mut().read = Some(task.abort_handle());
        let actions = self.clone();
        if slint::spawn_local(async move {
            let result = task.await;
            if actions
                .session()
                .is_none_or(|(_, current)| current != session)
                || !actions.state.borrow().accepts_read(request)
            {
                return;
            }
            let Some(window) = actions.window.upgrade() else {
                return;
            };
            let global = window.global::<PostActions>();
            {
                let mut state = actions.state.borrow_mut();
                state.read = None;
                state.loading = false;
            }
            global.set_busy(false);
            global.set_searched(true);
            match result {
                Ok((Ok(items), saved)) => {
                    actions.accept(items, saved, page, revision);
                    actions.render(&window);
                }
                Ok((Err(error), _)) => {
                    if matches!(error.status(), Some(401 | 403 | 404)) {
                        actions.state.borrow_mut().clear_results();
                        actions.render(&window);
                    }
                    global.set_error_text(error.to_string().into());
                }
                Err(_) => global.set_error_text("The message request did not complete.".into()),
            }
        })
        .is_err()
        {
            self.state.borrow_mut().cancel_read();
            global.set_busy(false);
            global.set_error_text("The message request could not start.".into());
        }
    }

    fn accept(&self, page: ActionPage, saved: Option<HashSet<String>>, index: u32, revision: u64) {
        let mut state = self.state.borrow_mut();
        if revision == state.saved_revision {
            if let Some(saved) = saved {
                state.saved = saved;
            }
        }
        if index == 0 {
            state.rows.clear();
        }
        let mut ids: HashSet<_> = state.rows.iter().map(|post| post.id.clone()).collect();
        state.rows.extend(
            page.posts
                .into_iter()
                .filter(|post| ids.insert(post.id.clone())),
        );
        state.next_page = index.saturating_add(1);
        state.has_more = page.has_more;
    }

    fn open(&self, id: String) {
        if self.session().is_some() && self.state.borrow().rows.iter().any(|post| post.id == id) {
            // The conversation controller reserves its own newer navigation
            // generation before it asks the backend for an authorized context.
            self.close();
            (self.open_result)(id);
        }
    }

    pub fn invalidate_live(self: &Rc<Self>) {
        let (query, request) = {
            let mut state = self.state.borrow_mut();
            // Keep an already scheduled refresh so a stream of edits cannot postpone it.
            if state.loading && state.read.is_none() {
                return;
            }
            let Some(query) = state.query.clone() else {
                return;
            };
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

    fn render(&self, window: &Postroom) {
        let global = window.global::<PostActions>();
        let state = self.state.borrow();
        let saved_view = global.get_saved_mode();
        let rows: Vec<_> = state
            .rows
            .iter()
            .map(|post| ActionRow {
                id: post.id.as_str().into(),
                author: post.author.as_str().into(),
                body: snippet(&post.body).into(),
                thread_reply: !post.root_id.is_empty(),
                saved: saved_view || state.saved.contains(&post.id),
            })
            .collect();
        let has_more = state.has_more;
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
    }
}

fn snippet(body: &str) -> String {
    let body = body.trim();
    if body.is_empty() {
        return "Message with no text".to_owned();
    }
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
