use std::collections::HashSet;

pub(crate) fn has_removed_room<T>(old: &[T], new: &[T], id: impl Fn(&T) -> &str) -> bool {
    // A single forward scan handles unchanged order and insertions without allocating.
    let mut remaining = new.iter();
    let mut old_ids = old.iter().map(&id);
    while let Some(old_id) = old_ids.next() {
        if !remaining.any(|room| id(room) == old_id) {
            // The matched prefix is already known to exist. Check the other IDs
            // against the full set because order and duplicate counts may differ.
            let new_ids: HashSet<_> = new.iter().map(&id).collect();
            return !new_ids.contains(old_id) || old_ids.any(|old_id| !new_ids.contains(old_id));
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::has_removed_room;

    fn original(old: &[&str], new: &[&str]) -> bool {
        old.iter()
            .any(|id| !new.iter().any(|candidate| candidate == id))
    }

    #[test]
    fn handles_insertions_reordering_and_revocations_by_id() {
        let cases: &[(&[&str], &[&str], bool)] = &[
            (&[], &[], false),
            (&[], &["a"], false),
            (&["a"], &[], true),
            (&["general", "private"], &["general", "private"], false),
            (
                &["general", "private"],
                &["general", "private", "new"],
                false,
            ),
            (
                &["general", "private"],
                &["general", "new", "private"],
                false,
            ),
            (&["general", "private"], &["private", "general"], false),
            (&["general", "private"], &["general"], true),
            (&["private", "general"], &["general"], true),
            (&["general", "private"], &["general", "new"], true),
            (&["a", "b", "a"], &["b", "a"], false),
            (&["a", "b", "a"], &["a", "a"], true),
        ];
        for &(old, new, expected) in cases {
            assert_eq!(original(old, new), expected);
            assert_eq!(
                has_removed_room(old, new, |id| id),
                expected,
                "{old:?} → {new:?}"
            );
        }
    }

    #[test]
    fn ignores_metadata_changes() {
        let old = [("general", 0), ("private", 1)];
        let new = [("general", 2), ("private", 0)];
        assert!(!has_removed_room(&old, &new, |room| room.0));
    }

    #[test]
    fn agrees_with_original_for_all_short_id_sequences() {
        let mut sequences = vec![Vec::new()];
        for length in 1..=4 {
            let next = sequences
                .iter()
                .filter(|ids| ids.len() == length - 1)
                .flat_map(|ids| {
                    ["a", "b", "c"].map(|id| {
                        let mut next = ids.clone();
                        next.push(id);
                        next
                    })
                })
                .collect::<Vec<_>>();
            sequences.extend(next);
        }
        for old in &sequences {
            for new in &sequences {
                assert_eq!(
                    has_removed_room(old, new, |id| id),
                    original(old, new),
                    "{old:?} → {new:?}"
                );
            }
        }
    }

    #[test]
    fn agrees_with_original_for_large_channel_lists() {
        for size in [100, 1_000, 5_000] {
            let ids: Vec<_> = (0..size)
                .map(|index| format!("channel-{index:04}"))
                .collect();
            let old: Vec<_> = ids.iter().map(String::as_str).collect();
            let mut changed = old.clone();
            changed.insert(size / 2, "added");
            let mut reordered = changed.clone();
            reordered.reverse();
            let mut revoked = reordered.clone();
            revoked.retain(|id| *id != old[size - 1]);
            for new in [&old, &changed, &reordered, &revoked] {
                assert_eq!(has_removed_room(&old, new, |id| id), original(&old, new));
            }
        }
    }
}
