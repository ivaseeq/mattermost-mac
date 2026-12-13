#[derive(Clone, Copy)]
pub(crate) enum RoomFilter {
    All,
    Unread,
    Mentions,
}

pub(crate) fn matches_room(
    name: &str,
    unread: i32,
    mentions: i32,
    mode: RoomFilter,
    selected: bool,
    lowercase_query: &str,
) -> bool {
    let visible = match mode {
        RoomFilter::All => true,
        RoomFilter::Unread => unread > 0 || selected,
        RoomFilter::Mentions => mentions > 0 || selected,
    };
    visible && (lowercase_query.is_empty() || name.to_lowercase().starts_with(lowercase_query))
}

#[cfg(test)]
mod tests {
    use super::{RoomFilter::*, matches_room};

    #[test]
    fn selected_room_is_listed_once_before_and_after_reading_then_hides_on_leave() {
        let visible = |selected, active_unread| {
            [
                ("active", "Engineering", active_unread),
                ("next", "Support", 2),
                ("read", "Random", 0),
            ]
            .into_iter()
            .filter(|&(id, name, unread)| matches_room(name, unread, 0, Unread, id == selected, ""))
            .map(|(id, _, _)| id)
            .collect::<Vec<_>>()
        };

        assert_eq!(visible("active", 1), ["active", "next"]);
        assert_eq!(visible("active", 0), ["active", "next"]);
        assert_eq!(visible("next", 0), ["next"]);
    }

    #[test]
    fn prefix_search_narrows_both_modes_including_the_selected_room() {
        assert!(matches_room("Élodie", 1, 0, Unread, false, "élo"));
        assert!(matches_room("Élodie", 0, 0, All, false, "élo"));
        assert!(!matches_room("Élodie", 0, 0, Unread, false, "élo"));
        assert!(!matches_room("Élodie", 0, 0, Unread, true, "lod"));
        assert!(!matches_room("Élodie", 1, 0, All, true, "lod"));
    }

    #[test]
    fn mentions_exclude_ordinary_unread_and_keep_a_matching_open_room() {
        assert!(matches_room("Проект", 3, 2, Mentions, false, "про"));
        assert!(!matches_room("Проект", 3, 0, Mentions, false, "про"));
        assert!(matches_room("Проект", 0, 0, Mentions, true, "про"));
        assert!(!matches_room("Проект", 0, 0, Mentions, true, "друг"));
    }
}
