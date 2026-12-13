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

const ACTIVITY_WINDOW_MS: i64 = 7 * 24 * 60 * 60 * 1_000;

#[derive(Clone, Copy)]
pub(crate) struct ActivityRoom<'a> {
    pub id: &'a str,
    pub last_post_at: i64,
    pub favorite: bool,
    pub selected: bool,
}

pub(crate) fn activity_order<'a>(
    rooms: impl IntoIterator<Item = ActivityRoom<'a>>,
    now: i64,
) -> Vec<usize> {
    let cutoff = now.saturating_sub(ACTIVITY_WINDOW_MS).max(1);
    let mut eligible: Vec<_> = rooms
        .into_iter()
        .enumerate()
        .filter(|(_, room)| room.selected || (cutoff..=now).contains(&room.last_post_at))
        .collect();
    eligible.sort_unstable_by(|(a_index, a), (b_index, b)| {
        b.favorite
            .cmp(&a.favorite)
            .then(b.last_post_at.cmp(&a.last_post_at))
            .then(a.id.cmp(b.id))
            .then(a_index.cmp(b_index))
    });
    let mut seen = std::collections::HashSet::with_capacity(eligible.len());
    eligible
        .into_iter()
        .filter_map(|(index, room)| seen.insert(room.id).then_some(index))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{ActivityRoom, RoomFilter::*, activity_order, matches_room};

    #[test]
    fn activity_uses_server_time_eligible_rows_and_a_stable_order() {
        const DAY: i64 = 86_400_000;
        let now = 10 * DAY;
        let rows = [
            ("b", now, false, false),
            ("old", now - 7 * DAY - 1, false, false),
            ("selected", 0, false, true),
            ("a", now, false, false),
            ("a", now, false, false),
            ("favorite", now - 7 * DAY, true, false),
            ("stale-favorite", -1, true, false),
            ("future", now + 1, false, false),
        ];
        let rooms = rows.map(|(id, last_post_at, favorite, selected)| ActivityRoom {
            id,
            last_post_at,
            favorite,
            selected,
        });
        assert_eq!(activity_order(rooms, now), [5, 3, 0, 2]);
        let mut rooms = rooms;
        rooms[2].selected = false;
        assert_eq!(activity_order(rooms, now + 1), [7, 3, 0]);
    }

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
