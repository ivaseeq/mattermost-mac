use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::Duration;

use mm_client::{Client, Error, ReactionCount};
use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel, Weak};
use tokio::runtime::Handle;

use crate::{Postroom, ReactionChip, ReactionState, Reactions as ReactionPanel};

pub(crate) struct Reactions {
    state: Rc<RefCell<State>>,
    ui: Weak<Postroom>,
}

struct State {
    current_client: Box<dyn Fn() -> Option<(Client, u64)>>,
    epoch: Option<u64>,
    next_identity: u64,
    posts: HashMap<String, Row>,
    in_flight: HashSet<(u64, String)>,
    on_confirmed_emoji: Option<Box<dyn Fn(u64, String, &'static str)>>,
}

struct Row {
    identity: u64,
    model: Rc<VecModel<ReactionState>>,
    counts: Vec<ReactionCount>,
    chips: Rc<VecModel<ReactionChip>>,
    pending: bool,
    notice: SharedString,
}

struct Completion {
    post: String,
    identity: u64,
    epoch: u64,
    emoji: String,
    present: bool,
    write: Result<(), Error>,
    counts: Result<Vec<ReactionCount>, Error>,
}

impl Completion {
    fn emoji_for_history(&self) -> Option<&'static str> {
        // This read follows the write. An explicit denial retires the emoji
        // even before the controller receives a membership event.
        let access_lost = matches!(
            self.counts.as_ref().err().copied().and_then(Error::status),
            Some(403 | 404)
        );
        crate::composer::emoji_history::acknowledged_reaction(
            &self.emoji,
            self.present,
            self.write.is_ok() && !access_lost,
        )
    }
}

pub(crate) fn wire_reactions(
    ui: &Postroom,
    runtime: Handle,
    current_client: impl Fn() -> Option<(Client, u64)> + 'static,
) -> Rc<Reactions> {
    let state = Rc::new(RefCell::new(State {
        current_client: Box::new(current_client),
        epoch: None,
        next_identity: 0,
        posts: HashMap::new(),
        in_flight: HashSet::new(),
        on_confirmed_emoji: None,
    }));
    let panel = ui.global::<ReactionPanel>();
    let rows = state.clone();
    panel.on_state_for(move |post, _revision| {
        rows.borrow()
            .posts
            .get(post.as_str())
            .map(|row| ModelRc::from(row.model.clone()))
            .unwrap_or_default()
    });
    let rows = state.clone();
    panel.on_message_link(move |post| {
        let state = rows.borrow();
        let Some((client, epoch)) = (state.current_client)() else {
            return SharedString::default();
        };
        if state.epoch != Some(epoch) || !state.posts.contains_key(post.as_str()) {
            return SharedString::default();
        }
        client
            .post_permalink(post.as_str())
            .unwrap_or_default()
            .into()
    });

    let (sender, receiver) = mpsc::channel();
    let timer = Rc::new(Timer::default());
    let rows = state.clone();
    let poller = Rc::downgrade(&timer);
    let deliver = move || {
        while let Ok(completed) = receiver.try_recv() {
            finish_reaction(&mut rows.borrow_mut(), completed);
        }
        if rows.borrow().in_flight.is_empty() {
            if let Some(timer) = poller.upgrade() {
                timer.stop();
            }
        }
    };
    let rows = state.clone();
    let deliver = Rc::new(deliver);
    panel.on_toggle(move |post, name| {
        let mut state = rows.borrow_mut();
        let Some((client, epoch)) = (state.current_client)() else {
            return;
        };
        if state.epoch != Some(epoch) {
            return;
        }
        let post = post.to_string();
        let key = (epoch, post.clone());
        if state.in_flight.contains(&key) {
            return;
        }
        let Some(row) = state.posts.get_mut(&post) else {
            return;
        };
        let name = name.trim();
        let name = name
            .strip_prefix(':')
            .and_then(|name| name.strip_suffix(':'))
            .unwrap_or(name)
            .to_ascii_lowercase();
        let present = !row
            .counts
            .iter()
            .any(|count| count.emoji == name && count.mine);
        row.pending = true;
        row.notice = SharedString::default();
        row.publish();
        let identity = row.identity;
        state.in_flight.insert(key);
        let sender = sender.clone();
        runtime.spawn(async move {
            let write = client.set_reaction(&post, name.as_str(), present).await;
            let counts = client.reactions(&post).await;
            let _ = sender.send(Completion {
                post,
                identity,
                epoch,
                emoji: name,
                present,
                write,
                counts,
            });
        });
        if !timer.running() {
            let deliver = deliver.clone();
            timer.start(TimerMode::Repeated, Duration::from_millis(40), move || {
                deliver()
            });
        }
    });

    Rc::new(Reactions {
        state,
        ui: ui.as_weak(),
    })
}

impl Reactions {
    pub(crate) fn on_confirmed_emoji(
        &self,
        callback: impl Fn(u64, String, &'static str) + 'static,
    ) {
        self.state.borrow_mut().on_confirmed_emoji = Some(Box::new(callback));
    }

    /// Replace the visible membership and update only rows whose counts changed.
    pub(crate) fn show_posts(&self, posts: impl IntoIterator<Item = (String, Vec<ReactionCount>)>) {
        let mut state = self.state.borrow_mut();
        let epoch = (state.current_client)().map(|(_, epoch)| epoch);
        let account_changed = epoch != state.epoch;
        if account_changed {
            state.epoch = epoch;
            state.posts.clear();
        }
        let mut previous = std::mem::take(&mut state.posts);
        let mut membership_changed = account_changed;
        if let Some(epoch) = epoch {
            for (post, counts) in posts {
                if state.posts.contains_key(&post) {
                    continue;
                }
                let row = if let Some(mut row) = previous.remove(&post) {
                    if !row.pending && row.counts != counts {
                        row.counts = counts;
                        row.publish();
                    }
                    row
                } else {
                    membership_changed = true;
                    state.next_identity += 1;
                    let row = Row {
                        identity: state.next_identity,
                        model: Rc::new(VecModel::default()),
                        counts,
                        chips: Rc::new(VecModel::default()),
                        pending: state.in_flight.contains(&(epoch, post.clone())),
                        notice: SharedString::default(),
                    };
                    row.model.push(row.presentation());
                    row.publish();
                    row
                };
                state.posts.insert(post, row);
            }
        }
        drop(state);
        if membership_changed || !previous.is_empty() {
            self.invalidate();
        }
    }

    pub(crate) fn reset(&self) {
        let mut state = self.state.borrow_mut();
        state.epoch = None;
        state.posts.clear();
        drop(state);
        self.invalidate();
    }

    fn invalidate(&self) {
        if let Some(ui) = self.ui.upgrade() {
            let panel = ui.global::<ReactionPanel>();
            panel.set_revision(panel.get_revision().wrapping_add(1));
        }
    }
}

impl Row {
    fn publish(&self) {
        let chips: Vec<_> = self
            .counts
            .iter()
            .map(|count| {
                let symbol = match count.emoji.as_str() {
                    "+1" | "thumbsup" => "👍".into(),
                    "heart" => "❤️".into(),
                    "tada" => "🎉".into(),
                    "eyes" => "👀".into(),
                    "white_check_mark" => "✅".into(),
                    name => format!(":{name}:").into(),
                };
                ReactionChip {
                    emoji: count.emoji.as_str().into(),
                    symbol,
                    count: count.count.try_into().unwrap_or(i32::MAX),
                    mine: count.mine,
                }
            })
            .collect();
        if self.chips.row_count() == chips.len()
            && self
                .chips
                .iter()
                .zip(&chips)
                .all(|(current, next)| current.emoji == next.emoji)
        {
            for (index, chip) in chips.into_iter().enumerate() {
                if self.chips.row_data(index) != Some(chip.clone()) {
                    self.chips.set_row_data(index, chip);
                }
            }
        } else {
            self.chips.set_vec(chips);
        }
        self.model.set_row_data(0, self.presentation());
    }

    fn presentation(&self) -> ReactionState {
        ReactionState {
            chips: ModelRc::from(self.chips.clone()),
            pending: self.pending,
            notice: self.notice.clone(),
        }
    }
}

fn finish_reaction(state: &mut State, completed: Completion) {
    state
        .in_flight
        .remove(&(completed.epoch, completed.post.clone()));
    if state.epoch != Some(completed.epoch)
        || (state.current_client)().map(|(_, epoch)| epoch) != state.epoch
    {
        return;
    }
    let Some(row) = state.posts.get_mut(&completed.post) else {
        return;
    };
    row.pending = false;
    if row.identity != completed.identity {
        row.publish();
        return;
    }
    let used = completed.emoji_for_history();
    row.notice = match (&completed.write, &completed.counts) {
        (Err(error), _) => format!("Could not confirm the reaction change. {error}").into(),
        (Ok(()), Err(_)) => {
            "Reaction updated. Counts will refresh when the server responds.".into()
        }
        (Ok(()), Ok(_)) => SharedString::default(),
    };
    if let Ok(counts) = completed.counts {
        row.counts = counts;
    } else if completed.write.is_ok() {
        // Keep the acknowledged local toggle usable while a fresh count is unavailable.
        if let Some(count) = row
            .counts
            .iter_mut()
            .find(|count| count.emoji == completed.emoji)
        {
            if count.mine != completed.present {
                count.mine = completed.present;
                count.count = if count.mine {
                    count.count.saturating_add(1)
                } else {
                    count.count.saturating_sub(1)
                };
            }
        } else if completed.present {
            row.counts.push(ReactionCount {
                emoji: completed.emoji,
                count: 1,
                mine: true,
            });
            row.counts
                .sort_by(|left, right| left.emoji.cmp(&right.emoji));
        }
        row.counts.retain(|count| count.count > 0);
    }
    row.publish();
    if let (Some(glyph), Some(confirm)) = (used, &state.on_confirmed_emoji) {
        confirm(completed.epoch, completed.post, glyph);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emoji_history_respects_access_denial_on_the_read_after_a_successful_reaction_write() {
        let mut completed = Completion {
            post: "fixture-post".into(),
            identity: 1,
            epoch: 1,
            emoji: "heart".into(),
            present: true,
            write: Ok(()),
            counts: Ok(Vec::new()),
        };
        assert_eq!(completed.emoji_for_history(), Some("❤️"));

        for status in ["403", "404"] {
            completed.counts = Err(Error::Http(status.parse().unwrap()));
            assert_eq!(completed.emoji_for_history(), None, "GET status {status}");
        }

        completed.counts = Err(Error::Transport);
        assert_eq!(completed.emoji_for_history(), Some("❤️"));
    }
}
