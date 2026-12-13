use std::rc::Rc;
use std::time::Duration;

use mm_client::Post;
use slint::{ComponentHandle, Model};

use crate::{PostActions, PostRow, Postroom};

use super::{Actions, Query, snippet};

enum Change {
    Edit(String, i64),
    Delete,
    Pin(bool),
}

pub(crate) struct ConfirmedChange {
    pub room: String,
    id: String,
    change: Change,
}

impl ConfirmedChange {
    pub(crate) fn removes(&self, id: &str) -> bool {
        matches!(self.change, Change::Delete) && self.id == id
    }

    pub(crate) fn update(&self, post: &mut Post) {
        if post.id != self.id || post.channel_id != self.room {
            return;
        }
        match &self.change {
            Change::Edit(body, edited_at) if post.edited_at <= *edited_at => {
                post.body.clone_from(body);
                post.edited_at = *edited_at;
            }
            Change::Pin(pinned) => post.pinned = *pinned,
            _ => {}
        }
    }

    pub(crate) fn apply_to(&self, posts: &mut Vec<Post>) {
        posts.retain_mut(|post| {
            if post.channel_id == self.room
                && (self.removes(&post.id) || self.removes(&post.root_id))
            {
                return false;
            }
            self.update(post);
            true
        });
    }
}

#[derive(Clone)]
pub(super) struct MutationTarget {
    room: String,
    id: String,
    original: String,
    suspended_text: Option<String>,
}

enum Mutation {
    Edit(String),
    Delete,
    Pin(bool),
}

impl Actions {
    pub(super) fn wire_mutations(self: &Rc<Self>, global: &PostActions<'_>) {
        let handler = self.clone();
        global.on_edit_message(move |row| handler.queue_edit(row, false));
        let handler = self.clone();
        global.on_delete_message(move |row| handler.queue_edit(row, true));
        let handler = self.clone();
        global.on_cancel_mutation(move || handler.close_editor());
        let handler = self.clone();
        global.on_confirm_mutation(move || handler.confirm_edit());
        let handler = self.clone();
        global.on_recheck_edit(move || handler.recheck_edit());
        let handler = self.clone();
        global.on_pin_message(move |id, pinned| handler.pin(id.into(), pinned));
    }

    fn queue_edit(self: &Rc<Self>, row: PostRow, delete: bool) {
        if !row.mine || row.system || row.id.is_empty() {
            return;
        }
        let Some((_, epoch)) = self.session() else {
            return;
        };
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let room = window.get_selected_room();
        let thread = window.get_thread_root();
        let revision = self.state.borrow().editor_revision;
        let actions = self.clone();

        // Let the row menu finish closing before the window shows the editor.
        // Navigation and access changes invalidate the pending transition.
        slint::Timer::single_shot(Duration::from_millis(1), move || {
            let Some(window) = actions.window.upgrade() else {
                return;
            };
            if actions.state.borrow().editor_revision != revision
                || window.get_selected_room() != room
                || window.get_thread_root() != thread
                || !(actions.current_client)().is_some_and(|(_, current)| current == epoch)
            {
                return;
            }
            actions.begin_edit(&window, row, delete);
        });
    }

    fn begin_edit(&self, window: &Postroom, row: PostRow, delete: bool) {
        let room = window.get_selected_room();
        let mut state = self.state.borrow_mut();
        if state.mutating || state.editor.is_some() || room.is_empty() {
            return;
        }
        state.editor = Some(MutationTarget {
            room: room.into(),
            id: row.id.into(),
            original: row.body.to_string(),
            suspended_text: None,
        });
        drop(state);
        let global = window.global::<PostActions>();
        global.set_edit_has_files(row.files.row_count() > 0);
        global.set_edit_text(if delete {
            snippet(&row.body).into()
        } else {
            row.body
        });
        global.set_mutation_error("".into());
        global.set_mutation_mode(if delete { "delete" } else { "edit" }.into());
    }

    pub(super) fn close_editor(&self) {
        self.cancel_editor_check();
        self.state.borrow_mut().editor = None;
        if let Some(window) = self.window.upgrade() {
            let global = window.global::<PostActions>();
            global.set_mutation_mode("".into());
            global.set_mutation_error("".into());
            global.set_edit_text("".into());
            global.set_edit_suspended(false);
            global.set_edit_checking(false);
        }
    }

    fn cancel_editor_check(&self) {
        let mut state = self.state.borrow_mut();
        state.editor_revision = state.editor_revision.wrapping_add(1);
        if let Some(check) = state.editor_check.take() {
            check.abort();
        }
    }

    pub(super) fn suspend_edit(&self) -> bool {
        let Some(window) = self.window.upgrade() else {
            return false;
        };
        let global = window.global::<PostActions>();
        if global.get_mutation_mode() != "edit" || self.state.borrow().editor.is_none() {
            self.close_editor();
            return false;
        }
        self.cancel_editor_check();
        if let Some(editor) = self.state.borrow_mut().editor.as_mut() {
            editor
                .suspended_text
                .get_or_insert_with(|| global.get_edit_text().into());
        }
        global.set_edit_checking(false);
        global.set_edit_suspended(true);
        global.set_edit_text("".into());
        global.set_mutation_error("".into());
        true
    }

    pub(super) fn recheck_edit(self: &Rc<Self>) {
        let Some((client, epoch)) = self.session() else {
            return;
        };
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let (room, id, revision) = {
            let state = self.state.borrow();
            let Some(editor) = state.editor.as_ref() else {
                return;
            };
            if editor.suspended_text.is_none()
                || state.editor_check.is_some()
                || window.get_selected_room().as_str() != editor.room
            {
                return;
            }
            (
                editor.room.clone(),
                editor.id.clone(),
                state.editor_revision,
            )
        };
        let global = window.global::<PostActions>();
        global.set_edit_checking(true);
        global.set_mutation_error("".into());
        let task = self
            .runtime
            .spawn(async move { client.verify_edit_target(&room, &id).await });
        self.state.borrow_mut().editor_check = Some(task.abort_handle());
        let actions = self.clone();
        if slint::spawn_local(async move {
            let result = task.await.unwrap_or(Err(mm_client::Error::Transport));
            if actions
                .session()
                .is_some_and(|(_, current)| current == epoch)
            {
                actions.complete_edit_check(epoch, revision, result);
            }
        })
        .is_err()
        {
            self.cancel_editor_check();
            global.set_edit_checking(false);
            global.set_mutation_error("Could not check access. Try again.".into());
        }
    }

    fn complete_edit_check(&self, epoch: u64, revision: u64, result: mm_client::Result<()>) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let mut state = self.state.borrow_mut();
        if state.editor_revision != revision {
            return;
        }
        state.editor_check = None;
        let Some(editor) = state.editor.as_mut() else {
            return;
        };
        if window.get_selected_room().as_str() != editor.room {
            drop(state);
            self.close_editor();
            return;
        }
        let global = window.global::<PostActions>();
        global.set_edit_checking(false);
        match result {
            Ok(()) => {
                if let Some(text) = editor.suspended_text.take() {
                    global.set_edit_text(text.into());
                    global.set_edit_suspended(false);
                }
            }
            Err(error) if matches!(error.status(), Some(401 | 403 | 404)) => {
                drop(state);
                self.close_editor();
                (self.report)(
                    epoch,
                    "This message is no longer available to this account.".into(),
                );
            }
            Err(error) => global.set_mutation_error(error.to_string().into()),
        }
    }

    fn confirm_edit(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let target = self.state.borrow().editor.clone();
        let Some(target) = target else { return };
        if target.suspended_text.is_some() {
            return;
        }
        let global = window.global::<PostActions>();
        let mutation = if global.get_mutation_mode() == "delete" {
            Mutation::Delete
        } else {
            Mutation::Edit(global.get_edit_text().into())
        };
        self.mutate(target, mutation, true);
    }

    fn pin(self: &Rc<Self>, id: String, pinned: bool) {
        if let Some(window) = self.window.upgrade() {
            self.mutate(
                MutationTarget {
                    room: window.get_selected_room().into(),
                    id,
                    original: String::new(),
                    suspended_text: None,
                },
                Mutation::Pin(pinned),
                false,
            );
        }
    }

    fn mutate(self: &Rc<Self>, target: MutationTarget, mutation: Mutation, from_editor: bool) {
        let Some((client, epoch)) = self.session() else {
            return;
        };
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let mut state = self.state.borrow_mut();
        if state.mutating
            || target.id.is_empty()
            || target.room.is_empty()
            || window.get_selected_room().as_str() != target.room
            || (from_editor
                && state
                    .editor
                    .as_ref()
                    .is_none_or(|editor| editor.suspended_text.is_some()))
        {
            return;
        }
        state.mutating = true;
        drop(state);
        let global = window.global::<PostActions>();
        global.set_mutating(true);
        global.set_mutation_error("".into());
        let MutationTarget {
            room, id, original, ..
        } = target;
        let task = self.runtime.spawn(async move {
            let result = match mutation {
                Mutation::Edit(text) => client
                    .edit_post(&room, &id, &original, &text)
                    .await
                    .map(|post| Change::Edit(post.body, post.edited_at)),
                Mutation::Delete => client
                    .delete_post(&room, &id)
                    .await
                    .map(|()| Change::Delete),
                Mutation::Pin(pinned) => client
                    .set_post_pinned(&room, &id, pinned)
                    .await
                    .map(|()| Change::Pin(pinned)),
            };
            (room, id, result)
        });
        let actions = self.clone();
        if slint::spawn_local(async move {
            let result = task.await;
            if actions
                .session()
                .is_none_or(|(_, current)| current != epoch)
            {
                return;
            }
            let Some(window) = actions.window.upgrade() else {
                return;
            };
            let global = window.global::<PostActions>();
            actions.state.borrow_mut().mutating = false;
            global.set_mutating(false);
            let (room, id, result) = match result {
                Ok(result) => result,
                Err(_) => {
                    actions.mutation_error(&window, epoch, "The message request did not complete.");
                    return;
                }
            };
            match result {
                Ok(change) => {
                    let change = ConfirmedChange { room, id, change };
                    {
                        let mut state = actions.state.borrow_mut();
                        change.apply_to(&mut state.rows);
                        if matches!(&state.query, Some(Query::Pinned(_))) {
                            state.rows.retain(|post| post.pinned);
                        }
                    }
                    actions.render(&window);
                    actions.invalidate_live();
                    if from_editor {
                        actions.close_editor();
                    }
                    (actions.confirmed)(epoch, change);
                }
                Err(error) => {
                    if from_editor && error.is_unauthorized() {
                        actions.close_editor();
                    } else if from_editor
                        && matches!(error.status(), Some(403 | 404))
                        && actions.suspend_edit()
                    {
                        actions.recheck_edit();
                    }
                    if error.may_have_sent() || matches!(error.status(), Some(401 | 403 | 404)) {
                        actions.invalidate_live();
                    }
                    if window.get_selected_room().as_str() == room {
                        let message = if error.may_have_sent() {
                            format!(
                                "{error} Refresh to confirm the current message before retrying."
                            )
                        } else {
                            error.to_string()
                        };
                        actions.mutation_error(&window, epoch, &message);
                    }
                }
            }
        })
        .is_err()
        {
            self.state.borrow_mut().mutating = false;
            global.set_mutating(false);
            self.mutation_error(&window, epoch, "The message request could not start.");
        }
    }

    fn mutation_error(&self, window: &Postroom, epoch: u64, message: &str) {
        let global = window.global::<PostActions>();
        if global.get_mutation_mode() != "" || global.get_visible() {
            global.set_mutation_error(message.into());
        } else {
            (self.report)(epoch, message.into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::{Navigation, RoomLine, Snapshot, Visibility};
    use crate::post_actions::wire_actions;
    use crate::{ActionRow, Ui, render};
    use std::cell::Cell;

    #[test]
    fn deferred_editor_checks_authorship_and_membership_before_displaying_text() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        i_slint_backend_testing::init_no_event_loop();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                stream.read_exact(&mut byte).unwrap();
                request.extend(byte);
            }
            assert!(request.starts_with(b"GET /api/v4/users/me "));
            let body = r#"{"id":"fixture-author","username":"writer"}"#;
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        });
        let client = runtime
            .block_on(mm_client::Client::resume(&base, "fixture-token"))
            .unwrap();
        server.join().unwrap();
        let window = Postroom::new().unwrap();
        window.set_signed_in(true);
        window.set_selected_room("source-room".into());
        let _actions = wire_actions(
            &window,
            runtime.handle().clone(),
            move || Some((client.clone(), 1)),
            |_| {},
            |_, _| {},
            |_, _| {},
        );
        let global = window.global::<PostActions>();
        let row = |mine| PostRow {
            id: "fixture-post".into(),
            body: "Fixture message".into(),
            mine,
            ..PostRow::default()
        };
        let frame = || i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(32));

        global.invoke_edit_message(row(false));
        frame();
        assert!(global.get_edit_text().is_empty());
        assert!(global.get_mutation_mode().is_empty());

        global.invoke_edit_message(row(true));
        assert!(global.get_mutation_mode().is_empty());
        global.invoke_membership_changed(true, true, "".into());
        frame();
        assert!(global.get_edit_text().is_empty());
        assert!(global.get_mutation_mode().is_empty());

        global.invoke_edit_message(row(true));
        frame();
        assert_eq!(global.get_mutation_mode(), "edit");
        assert_eq!(global.get_edit_text(), "Fixture message");
    }

    #[test]
    fn edit_survives_disconnect_but_results_and_old_checks_do_not() {
        i_slint_backend_testing::init_no_event_loop();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let window = Postroom::new().unwrap();
        let ui_state = Ui::default();
        let navigation = Navigation::default();
        let visibility = Visibility::default();
        let opened = Rc::new(Cell::new(false));
        let actions = wire_actions(
            &window,
            runtime.handle().clone(),
            || None,
            {
                let opened = opened.clone();
                move |_| opened.set(true)
            },
            |_, _| {},
            |_, _| {},
        );
        let global = window.global::<PostActions>();
        let mut view = Snapshot {
            signed_in: true,
            epoch: 1,
            post_access_online: true,
            rooms: vec![RoomLine {
                id: "source-room".into(),
                name: "Source".into(),
                detail: String::new(),
                unread: 0,
                mentions: 0,
                last_post_at: 0,
                direct: false,
            }],
            ..Snapshot::default()
        };
        view.selection.room(Some("source-room".into()));
        render(
            &window,
            &ui_state,
            &navigation,
            &visibility,
            view.clone().into(),
        );

        let draft = "My unfinished edit";
        actions.state.borrow_mut().editor = Some(MutationTarget {
            room: "source-room".into(),
            id: "source-post".into(),
            original: "Original body".into(),
            suspended_text: None,
        });
        actions.state.borrow_mut().rows.push(Post {
            channel_id: "source-room".into(),
            id: "stale-result".into(),
            body: "Private result".into(),
            root_id: String::new(),
            user_id: "peer".into(),
            author: "Peer".into(),
            created_at: 0,
            edited_at: 0,
            pinned: false,
            system: false,
            reply_count: 0,
            pending_id: String::new(),
            files: vec![],
            reactions: vec![],
        });
        actions.model.push(ActionRow {
            id: "stale-result".into(),
            body: "Private result".into(),
            ..Default::default()
        });
        global.set_visible(true);
        global.set_mutation_mode("edit".into());
        global.set_edit_text(draft.into());

        view.post_access_online = false;
        view.membership_revision += 1;
        render(
            &window,
            &ui_state,
            &navigation,
            &visibility,
            view.clone().into(),
        );
        assert!(global.get_edit_suspended());
        assert!(global.get_edit_text().is_empty());
        assert_eq!(global.get_rows().row_count(), 0);
        assert!(actions.state.borrow().rows.is_empty());
        global.invoke_open_result("stale-result".into());
        assert!(!opened.get());

        let old_check = actions.state.borrow().editor_revision;
        view.post_access_online = true;
        view.membership_revision += 1;
        render(
            &window,
            &ui_state,
            &navigation,
            &visibility,
            view.clone().into(),
        );
        actions.complete_edit_check(1, old_check, Ok(()));
        assert!(global.get_edit_text().is_empty());

        // The real-server test exercises the permission preflight whose result is delivered here.
        let current_check = actions.state.borrow().editor_revision;
        actions.complete_edit_check(1, current_check, Ok(()));
        assert!(!global.get_edit_suspended());
        assert_eq!(global.get_edit_text(), draft);

        assert!(actions.suspend_edit());
        let denied_check = actions.state.borrow().editor_revision;
        window.set_selected_room("other-room".into());
        actions.complete_edit_check(1, denied_check, Ok(()));
        assert!(actions.state.borrow().editor.is_none());
        assert!(global.get_edit_text().is_empty());
        assert!(global.get_mutation_mode().is_empty());
    }
}
