use mm_client::{Post, Room, Team};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Destination {
    pub room: String,
    pub root: Option<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Draft {
    pub text: String,
    pub edit: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct Attempt {
    pub id: String,
    pub draft: Draft,
    pub checking: bool,
}

#[derive(Default)]
pub(crate) struct Drafts {
    pub entries: HashMap<Destination, Draft>,
    pub attempts: HashMap<Destination, Attempt>,
}

impl Drafts {
    pub fn edit(&mut self, key: &Destination, draft: Draft) -> bool {
        let current = self.entries.entry(key.clone()).or_default();
        if draft.edit < current.edit {
            return false;
        }
        let changed = draft.text != current.text;
        *current = draft;
        changed
    }

    /// Clear only the exact editor revision that produced this send.
    pub fn acknowledge(&mut self, key: &Destination, id: &str) -> bool {
        let Some(attempt) = self.attempts.get(key).filter(|attempt| attempt.id == id) else {
            return false;
        };
        let clear = self.entries.get(key) == Some(&attempt.draft);
        self.attempts.remove(key);
        if clear {
            self.entries.get_mut(key).unwrap().text.clear();
        }
        clear
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Selection {
    pub team: String,
    pub room: Option<String>,
    pub root: Option<String>,
    pub revision: u64,
}

impl Selection {
    pub fn destination(&self, reply: bool) -> Option<Destination> {
        Some(Destination {
            room: self.room.clone()?,
            root: if reply {
                Some(self.root.clone()?)
            } else {
                None
            },
        })
    }

    pub fn room(&mut self, room: Option<String>) {
        self.room = room;
        self.thread(None);
    }

    pub fn thread(&mut self, root: Option<String>) {
        self.root = root;
        self.revision += 1;
    }

    pub fn matches(&self, other: &Selection) -> bool {
        self == other
    }
}

#[derive(Default)]
pub(crate) struct Workspace {
    pub selection: Selection,
    pub teams: Vec<Team>,
    pub rooms: Vec<Room>,
    pub posts: Vec<Post>,
    pub replies: Vec<Post>,
    pub drafts: Drafts,
    pub known_rooms: HashSet<String>,
}

impl Workspace {
    pub fn select_room(&mut self, room: Option<String>) {
        self.selection.room(room);
        self.posts.clear();
        self.replies.clear();
    }

    pub fn select_thread(&mut self, root: Option<String>) {
        self.selection.thread(root);
        self.replies.clear();
    }

    pub fn replace_rooms(&mut self, rooms: Vec<Room>) {
        self.known_rooms
            .extend(rooms.iter().map(|room| room.id.clone()));
        self.rooms = rooms;
    }

    pub fn install_rooms(&mut self, rooms: Vec<Room>) -> bool {
        self.replace_rooms(rooms);
        if self
            .selection
            .room
            .as_ref()
            .is_some_and(|selected| self.rooms.iter().any(|room| &room.id == selected))
        {
            return false;
        }

        let next = self.rooms.first().map(|room| room.id.clone());
        if next == self.selection.room {
            return false;
        }
        self.select_room(next);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn destination(root: Option<&str>) -> Destination {
        Destination {
            room: "room".into(),
            root: root.map(str::to_owned),
        }
    }

    fn draft(text: &str, edit: u64) -> Draft {
        Draft {
            text: text.into(),
            edit,
        }
    }

    #[test]
    fn stale_view_cannot_match_after_switching_back_or_reopening_a_thread() {
        let mut current = Selection::default();
        current.room(Some("first".into()));
        current.thread(Some("root".into()));
        let delayed = current.clone();
        current.room(Some("second".into()));
        current.room(Some("first".into()));
        current.thread(Some("root".into()));
        assert!(!current.matches(&delayed));
        assert_eq!(
            current.destination(true).unwrap().root.as_deref(),
            Some("root")
        );
    }

    #[test]
    fn acknowledgement_clears_one_editor_and_duplicate_cannot_clear_newer_text() {
        let mut drafts = Drafts::default();
        let channel = destination(None);
        let thread = destination(Some("root"));
        let sending = draft("reply", 2);
        drafts.edit(&channel, draft("channel draft", 1));
        drafts.edit(&thread, sending.clone());
        drafts.attempts.insert(
            thread.clone(),
            Attempt {
                id: "attempt".into(),
                draft: sending,
                checking: true,
            },
        );
        assert!(!drafts.acknowledge(&thread, "different attempt"));
        assert!(drafts.acknowledge(&thread, "attempt"));
        assert_eq!(drafts.entries[&channel].text, "channel draft");
        assert!(drafts.entries[&thread].text.is_empty());
        drafts.edit(&thread, draft("new reply", 3));
        assert!(!drafts.acknowledge(&thread, "attempt"));
        assert_eq!(drafts.entries[&thread].text, "new reply");
    }

    #[test]
    fn typing_during_unknown_delivery_preserves_even_identical_text() {
        let mut drafts = Drafts::default();
        let key = destination(None);
        let sending = draft("original", 1);
        drafts.edit(&key, sending.clone());
        drafts.attempts.insert(
            key.clone(),
            Attempt {
                id: "send".into(),
                draft: sending,
                checking: false,
            },
        );
        drafts.edit(&key, draft("newer", 2));
        drafts.edit(&key, draft("original", 3));
        assert!(!drafts.edit(&key, draft("late edit", 2)));
        assert!(!drafts.acknowledge(&key, "send"));
        assert_eq!(drafts.entries[&key], draft("original", 3));
        assert!(drafts.attempts.is_empty());
    }
}
