mod view;
pub(crate) use view::{clear_focus_request, update_controls, wire};

const LIMIT: usize = 32;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Address {
    pub team: String,
    pub room: String,
    pub thread: Option<String>,
    pub context: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Bookmark {
    pub channel: Position,
    pub reply: Position,
    pub editor: Option<Editor>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Position {
    pub post: Option<String>,
    pub relative_y: f32,
    pub offset: f32,
}

#[derive(Clone, Debug)]
pub(crate) struct Editor {
    pub reply: bool,
    pub edit: u64,
    pub anchor: i32,
    pub cursor: i32,
}

#[derive(Clone, Debug)]
struct Entry {
    id: u64,
    address: Address,
    bookmark: Bookmark,
}

#[derive(Default)]
pub(crate) struct History {
    entries: Vec<Entry>,
    current: Option<u64>,
    pending: Option<(u64, u64)>, // Navigation intent and entry ID.
    next_id: u64,
}

impl History {
    fn current_index(&self) -> Option<usize> {
        self.entries
            .iter()
            .position(|entry| Some(entry.id) == self.current)
    }

    fn step(&self, forward: bool) -> Option<&Entry> {
        if self.pending.is_some() {
            return None;
        }
        let index = self.current_index()?;
        let next = if forward {
            index.checked_add(1)?
        } else {
            index.checked_sub(1)?
        };
        self.entries.get(next)
    }

    fn remember(&mut self, address: &Address, channel: Position, reply: Position) {
        if let Some(index) = self.current_index()
            && self.entries[index].address == *address
        {
            let bookmark = &mut self.entries[index].bookmark;
            bookmark.channel = channel;
            bookmark.reply = reply;
        }
    }

    fn remember_editor(&mut self, address: &Address, editor: Editor) {
        if let Some(index) = self.current_index()
            && self.entries[index].address == *address
        {
            self.entries[index].bookmark.editor = Some(editor);
        }
    }

    fn prune(&mut self, mut allowed: impl FnMut(&Address) -> bool) {
        self.entries.retain(|entry| allowed(&entry.address));
    }

    fn observe(
        &mut self,
        intent: u64,
        ready: Option<&Address>,
        history_finished: bool,
    ) -> Option<Bookmark> {
        if let Some((expected, target)) = self.pending {
            if expected == intent {
                if !history_finished {
                    return None;
                }
                self.pending = None;
                if let Some(entry) = self
                    .entries
                    .iter()
                    .find(|entry| entry.id == target && Some(&entry.address) == ready)
                {
                    self.current = Some(target);
                    return Some(entry.bookmark.clone());
                }
                return None;
            }
            self.pending = None;
        }
        let address = ready?;
        if let Some(index) = self.current_index() {
            if self.entries[index].address == *address {
                return None;
            }
            self.entries.truncate(index + 1);
        }
        self.next_id = self.next_id.wrapping_add(1);
        self.current = Some(self.next_id);
        self.entries.push(Entry {
            id: self.next_id,
            address: address.clone(),
            bookmark: Bookmark::default(),
        });
        if self.entries.len() > LIMIT {
            self.entries.remove(0);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address(room: &str) -> Address {
        Address {
            team: "team".into(),
            room: room.into(),
            thread: None,
            context: None,
        }
    }

    #[test]
    fn only_confirmed_replay_moves_the_cursor() {
        let a = address("a");
        let b = address("b");
        let mut history = History::default();
        history.observe(1, Some(&a), false);
        history.remember(
            &a,
            Position {
                post: Some("first-visible".into()),
                relative_y: 17.,
                offset: 99.,
            },
            Position::default(),
        );
        history.observe(2, Some(&b), false);
        history.pending = Some((3, history.step(false).unwrap().id));
        assert!(history.observe(3, Some(&b), false).is_none());
        assert!(history.observe(3, Some(&b), true).is_none());
        assert_eq!(history.step(false).unwrap().address, a);
        history.pending = Some((4, history.step(false).unwrap().id));
        let bookmark = history.observe(4, Some(&a), true).unwrap();
        assert_eq!(bookmark.channel.post.as_deref(), Some("first-visible"));
        assert_eq!(bookmark.channel.relative_y, 17.);
        assert_eq!(history.step(true).unwrap().address, b);
    }

    #[test]
    fn revoked_and_superseded_destinations_do_not_survive() {
        let a = address("a");
        let b = address("b");
        let c = address("c");
        let mut history = History::default();
        history.observe(1, Some(&a), false);
        history.observe(2, Some(&b), false);
        history.pending = Some((3, history.step(false).unwrap().id));
        history.prune(|address| address != &a);
        history.observe(4, Some(&c), false);
        assert_eq!(history.step(false).unwrap().address, b);
        assert!(history.step(true).is_none());
        for id in 5..100 {
            history.observe(id, Some(&address(&id.to_string())), false);
        }
        assert_eq!(history.entries.len(), LIMIT);
    }

    #[test]
    fn distinct_results_in_one_room_keep_separate_addresses() {
        let channel = address("room");
        let mut first = channel.clone();
        first.context = Some("first".into());
        let mut second = channel.clone();
        second.context = Some("second".into());
        let mut history = History::default();
        history.observe(1, Some(&channel), false);
        history.observe(2, Some(&first), false);
        history.observe(3, Some(&second), false);
        history.pending = Some((4, history.step(false).unwrap().id));
        assert!(history.observe(4, Some(&first), true).is_some());
        assert_eq!(history.step(false).unwrap().address, channel);
        assert_eq!(history.step(true).unwrap().address, second);
    }
}
