use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use mm_client::{ActionPage, Client, Post};
use slint::{ComponentHandle, ModelRc, VecModel, Weak};
use tokio::runtime::Handle;

use crate::{ActionRow, PostActions, Postroom};

#[derive(Clone)]
enum Query {
    Search(String),
    Saved,
}

#[derive(Default)]
struct ViewState {
    session: Option<u64>,
    query: Option<Query>,
    request: u64,
    saved_revision: u64,
    rows: Vec<Post>,
    saved: HashSet<String>,
    saving: bool,
    loading: bool,
    next_page: u32,
    has_more: bool,
}

pub struct Actions {
    window: Weak<Postroom>,
    runtime: Handle,
    current_client: Box<dyn Fn() -> Option<(Client, u64)>>,
    open_result: Box<dyn Fn(String)>,
    state: RefCell<ViewState>,
}

pub fn wire_actions(
    window: &Postroom,
    runtime: Handle,
    current_client: impl Fn() -> Option<(Client, u64)> + 'static,
    open_result: impl Fn(String) + 'static,
) -> Rc<Actions> {
    let actions = Rc::new(Actions {
        window: window.as_weak(),
        runtime,
        current_client: Box::new(current_client),
        open_result: Box::new(open_result),
        state: RefCell::default(),
    });
    let global = window.global::<PostActions>();
    let handler = actions.clone();
    global.on_show_search(move || handler.show(false));
    let handler = actions.clone();
    global.on_show_saved(move || handler.show(true));
    let handler = actions.clone();
    global.on_close(move || handler.close());
    let handler = actions.clone();
    global.on_submit_search(move |terms| handler.search(terms.trim()));
    let handler = actions.clone();
    global.on_load_more(move || handler.load_more());
    let handler = actions.clone();
    global.on_open_result(move |id| handler.open(id.to_string()));
    let handler = actions.clone();
    global.on_set_saved(move |id, saved| handler.save(id.to_string(), saved));
    let handler = actions.clone();
    global.on_save_post(move |id| handler.save(id.to_string(), true));
    actions
}

impl Actions {
    pub fn reset(&self) {
        let request = self.state.borrow().request.wrapping_add(1);
        *self.state.borrow_mut() = ViewState {
            request,
            ..Default::default()
        };
        self.close();
        if let Some(window) = self.window.upgrade() {
            let global = window.global::<PostActions>();
            global.set_query("".into());
            global.set_saving(false);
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
            state.request = state.request.wrapping_add(1);
            state.query = None;
            state.loading = false;
            state.has_more = false;
            state.rows.clear();
        }
        if let Some(window) = self.window.upgrade() {
            let global = window.global::<PostActions>();
            global.set_visible(false);
            global.set_error_text("".into());
            global.set_notice("".into());
            global.set_busy(false);
            global.set_has_more(false);
            global.set_searched(false);
            global.set_rows(ModelRc::default());
        }
    }

    fn show(self: &Rc<Self>, saved: bool) {
        let Some(_) = self.session() else { return };
        self.close();
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let global = window.global::<PostActions>();
        global.set_saved_mode(saved);
        global.set_visible(true);
        if saved {
            self.fetch(Query::Saved, 0);
        }
    }

    fn search(self: &Rc<Self>, terms: &str) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let global = window.global::<PostActions>();
        if global.get_saved_mode() || !global.get_visible() {
            return;
        }
        if terms.is_empty() {
            global.set_error_text("Enter a message search.".into());
            return;
        }
        {
            let mut state = self.state.borrow_mut();
            state.rows.clear();
            state.has_more = false;
        }
        self.render(&window);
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
            state.request = state.request.wrapping_add(1);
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
            }
        });
        let actions = self.clone();
        if slint::spawn_local(async move {
            let result = task.await;
            if actions
                .session()
                .is_none_or(|(_, current)| current != session)
                || actions.state.borrow().request != request
            {
                return;
            }
            let Some(window) = actions.window.upgrade() else {
                return;
            };
            let global = window.global::<PostActions>();
            actions.state.borrow_mut().loading = false;
            global.set_busy(false);
            global.set_searched(true);
            match result {
                Ok((Ok(items), saved)) => {
                    actions.accept(items, saved, page, revision);
                    actions.render(&window);
                }
                Ok((Err(error), _)) => global.set_error_text(error.to_string().into()),
                Err(_) => global.set_error_text("The message request did not complete.".into()),
            }
        })
        .is_err()
        {
            self.state.borrow_mut().loading = false;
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
                    {
                        let mut state = actions.state.borrow_mut();
                        state.saved_revision = state.saved_revision.wrapping_add(1);
                        if saved {
                            state.saved.insert(id);
                        } else {
                            state.saved.remove(&id);
                            if saved_view {
                                state.rows.retain(|post| post.id != id);
                                state.has_more = false;
                            }
                        }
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
                    if saved_view {
                        // Removing an item shifts the flagged list's server page offsets.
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
        global.set_rows(ModelRc::new(VecModel::from(rows)));
        global.set_has_more(state.has_more);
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
