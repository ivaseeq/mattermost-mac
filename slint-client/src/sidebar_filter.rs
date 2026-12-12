pub(crate) fn matches_room(
    id: &str,
    name: &str,
    unread: i32,
    unread_only: bool,
    selected: &str,
    lowercase_query: &str,
) -> bool {
    (!unread_only || unread > 0 || id == selected)
        && (lowercase_query.is_empty() || name.to_lowercase().starts_with(lowercase_query))
}

#[cfg(test)]
mod tests {
    use super::matches_room;

    #[test]
    fn selected_room_is_listed_once_before_and_after_reading_then_hides_on_leave() {
        let visible = |selected, active_unread| {
            [
                ("active", "Engineering", active_unread),
                ("next", "Support", 2),
                ("read", "Random", 0),
            ]
            .into_iter()
            .filter(|&(id, name, unread)| matches_room(id, name, unread, true, selected, ""))
            .map(|(id, _, _)| id)
            .collect::<Vec<_>>()
        };

        assert_eq!(visible("active", 1), ["active", "next"]);
        assert_eq!(visible("active", 0), ["active", "next"]);
        assert_eq!(visible("next", 0), ["next"]);
    }

    #[test]
    fn prefix_search_narrows_both_modes_including_the_selected_room() {
        assert!(matches_room("dm", "Élodie", 1, true, "other", "élo"));
        assert!(matches_room("dm", "Élodie", 0, false, "other", "élo"));
        assert!(!matches_room("dm", "Élodie", 0, true, "other", "élo"));
        assert!(!matches_room("dm", "Élodie", 0, true, "dm", "lod"));
        assert!(!matches_room("dm", "Élodie", 1, false, "dm", "lod"));
    }
}
