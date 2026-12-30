use super::{Address, Bookmark, Editor, Position};
use crate::{
    HistoryRestore, Navigation, NavigationHistory, Postroom, Sender, Ui, UiState,
    controller::{Command, Snapshot},
    next_navigation, suspend_search_return,
};
use i_slint_core::{items::TextInput, window::WindowInner};
use slint::ComponentHandle;
use std::sync::atomic::Ordering;

#[cfg(test)]
#[path = "view_test.rs"]
mod tests;

pub(crate) fn wire(ui: &Postroom, state: &Ui, commands: &Sender, navigation: &Navigation) {
    let global = ui.global::<NavigationHistory>();
    let weak = ui.as_weak();
    let (state, commands, navigation) = (state.clone(), commands.clone(), navigation.clone());
    global.on_step({
        let state = state.clone();
        let weak = weak.clone();
        move |forward| {
            let Some(ui) = weak.upgrade() else {
                return false;
            };
            let mut state = state.lock().unwrap();
            if !state.view.signed_in || state.view.intent != navigation.load(Ordering::Acquire) {
                return false;
            }
            let Some(target) = state.navigation_history.step(forward).cloned() else {
                return false;
            };
            let intent = next_navigation(&navigation);
            let anchor = target.bookmark.channel.post.clone();
            if commands
                .send(Command::VisitHistory(
                    state.view.epoch,
                    intent,
                    target.address,
                    anchor,
                ))
                .is_ok()
            {
                state.navigation_history.pending = Some((intent, target.id));
                drop(state);
                suspend_search_return(&ui);
                let global = ui.global::<NavigationHistory>();
                global.set_can_back(false);
                global.set_can_forward(false);
                true
            } else {
                false
            }
        }
    });
    global.on_shortcut_allowed(move |apple| {
        weak.upgrade().is_some_and(|ui| {
            let item = WindowInner::from_pub(ui.window())
                .focus_item
                .borrow()
                .upgrade();
            item.and_then(|item| item.downcast::<TextInput>())
                .is_none_or(|input| {
                    apple
                        && TextInput::FIELD_OFFSETS
                            .preedit_text()
                            .apply_pin(input.as_pin_ref())
                            .get()
                            .is_empty()
                })
        })
    });
    global.on_remember_editor(move |destination, anchor, cursor| {
        let mut state = state.lock().unwrap();
        let Some(address) = state.view.history_address.clone() else {
            return;
        };
        let channel = format!("{}/{}", address.team, address.room);
        let reply = address
            .thread
            .as_ref()
            .is_some_and(|root| destination == format!("{channel}/{root}"));
        if !reply && destination != channel {
            return;
        }
        let Some(draft) = state.current_editor(reply) else {
            return;
        };
        let editor = Editor {
            reply,
            edit: draft.edit,
            anchor,
            cursor,
        };
        state.navigation_history.remember_editor(&address, editor);
    });
}

impl UiState {
    fn current_editor(&self, reply: bool) -> Option<&crate::workspace::Draft> {
        let key = self.view.selection.destination(reply)?;
        let saved = if reply {
            &self.view.reply_draft
        } else {
            &self.view.draft
        };
        Some(
            self.pending
                .get(&key)
                .filter(|draft| draft.edit > saved.edit)
                .unwrap_or(saved),
        )
    }

    fn history_position(&self, key: &str) -> Position {
        Position {
            post: self.anchors.get(key).map(|anchor| anchor.post.clone()),
            relative_y: self.anchors.get(key).map_or(0., |anchor| anchor.offset),
            offset: self.positions.get(key).copied().unwrap_or_default(),
        }
    }

    fn restore_position(&mut self, key: String, position: Position) {
        self.positions.insert(key.clone(), position.offset);
        if let Some(post) = position.post {
            self.anchors.insert(
                key,
                crate::StoredAnchor {
                    post,
                    offset: position.relative_y,
                },
            );
        } else {
            self.anchors.remove(&key);
        }
    }

    pub(crate) fn observe_history(
        &mut self,
        view: &Snapshot,
        width: f32,
        settled: bool,
    ) -> Option<HistoryRestore> {
        let previous = self.view.history_address.clone();
        let ready = view.history_address.as_ref();
        if let Some(address) = &previous
            && (view.intent != self.view.intent || ready != Some(address))
        {
            let channel = self.history_position(&address.room);
            let reply = address
                .thread
                .as_ref()
                .map(|root| self.history_position(&format!("thread:{root}")));
            self.navigation_history
                .remember(address, channel, reply.unwrap_or_default());
        }
        self.navigation_history.prune(|address| {
            !view.denied_rooms.contains_key(&address.room)
                && (view.teams.is_empty()
                    || view.teams.iter().any(|(team, _)| team == &address.team))
                && !(view.membership_revision != self.view.membership_revision
                    && address.team == view.selection.team
                    && address.team == self.view.selection.team
                    && self.view.rooms.iter().any(|room| room.id == address.room)
                    && !view.rooms.iter().any(|room| room.id == address.room))
        });
        if !settled {
            return None;
        }
        let bookmark = self
            .navigation_history
            .observe(view.intent, ready, view.history_finished);
        let address = ready?;
        if let Some(bookmark) = bookmark {
            return Some(self.restore_bookmark(view, address, bookmark, width));
        }
        // An original message supplies the starting anchor for a new visit
        // even if another location in the same room was viewed previously.
        if previous.as_ref() != Some(address)
            && let Some(post) = &address.context
        {
            let reply =
                address.thread.is_some() && view.replies.iter().any(|entry| entry.id == *post);
            let channel = address.thread.as_ref().filter(|_| reply).unwrap_or(post);
            let bookmark = Bookmark {
                channel: Position {
                    post: Some(channel.clone()),
                    ..Position::default()
                },
                reply: Position {
                    post: reply.then_some(post.clone()),
                    ..Position::default()
                },
                ..Bookmark::default()
            };
            let mut request = self.restore_bookmark(view, address, bookmark, width);
            request.editor = "".into();
            request.post = "".into();
            return Some(request);
        }
        None
    }

    fn restore_bookmark(
        &mut self,
        view: &Snapshot,
        address: &Address,
        bookmark: Bookmark,
        width: f32,
    ) -> HistoryRestore {
        let focus_post = if address.thread.is_none() && bookmark.editor.is_none() {
            bookmark
                .channel
                .post
                .as_ref()
                .filter(|id| {
                    view.posts
                        .iter()
                        .any(|post| post.id.as_str() == id.as_str())
                })
                .cloned()
        } else {
            None
        };
        self.restore_position(address.room.clone(), bookmark.channel);
        if let Some(root) = &address.thread {
            self.restore_position(format!("thread:{root}"), bookmark.reply);
        }
        let requested = bookmark.editor.as_ref();
        let reply = address.thread.is_some()
            && (width < 1110. || requested.is_none_or(|editor| editor.reply));
        let channel = format!("{}/{}", address.team, address.room);
        let editor = if reply {
            format!(
                "{channel}/{}",
                address.thread.as_deref().unwrap_or_default()
            )
        } else {
            channel
        };
        let saved = if reply {
            &view.reply_draft
        } else {
            &view.draft
        };
        let draft = view
            .selection
            .destination(reply)
            .and_then(|key| self.pending.get(&key))
            .filter(|draft| draft.edit > saved.edit)
            .unwrap_or(saved);
        let selection = requested.filter(|editor| {
            editor.reply == reply
                && editor.edit == draft.edit
                && [editor.anchor, editor.cursor].into_iter().all(|index| {
                    usize::try_from(index).is_ok_and(|index| draft.text.is_char_boundary(index))
                })
        });
        HistoryRestore {
            serial: 0,
            editor: if focus_post.is_none() {
                editor.into()
            } else {
                "".into()
            },
            post: focus_post.unwrap_or_default().into(),
            anchor: selection.map_or(-1, |editor| editor.anchor),
            cursor: selection.map_or(-1, |editor| editor.cursor),
        }
    }
}

pub(crate) fn update_controls(ui: &Postroom, state: &Ui, restore: Option<HistoryRestore>) {
    let (back, forward) = {
        let state = state.lock().unwrap();
        (
            state.navigation_history.step(false).is_some(),
            state.navigation_history.step(true).is_some(),
        )
    };
    let controls = ui.global::<NavigationHistory>();
    controls.set_can_back(back);
    controls.set_can_forward(forward);
    if let Some(mut restore) = restore {
        restore.serial = controls.get_restore().serial.wrapping_add(1);
        controls.set_restore(restore);
    }
}

pub(crate) fn clear_focus_request(ui: &Postroom) {
    let controls = ui.global::<NavigationHistory>();
    let mut restore = controls.get_restore();
    if !restore.editor.is_empty() || !restore.post.is_empty() {
        restore.editor = "".into();
        restore.post = "".into();
        controls.set_restore(restore);
    }
}
