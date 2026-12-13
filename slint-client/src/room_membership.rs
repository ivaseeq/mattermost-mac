use std::collections::HashSet;

pub(crate) fn has_removed_room<T>(old: &[T], new: &[T], id: impl Fn(&T) -> &str) -> bool {
    removed_room_ids(old, new, id).next().is_some()
}

pub(crate) fn removed_room_ids<'a, T>(
    old: &'a [T],
    new: &'a [T],
    id: impl Fn(&T) -> &str + 'a,
) -> impl Iterator<Item = &'a str> + 'a {
    // A single forward scan handles unchanged order and insertions without allocating.
    let mut remaining = new.iter();
    let unmatched = old.iter().position(|room| {
        let old_id = id(room);
        !remaining.any(|candidate| id(candidate) == old_id)
    });
    // The matched prefix already exists. Check the rest against the full set
    // by ID, yielding each missing occurrence in the old directory's order.
    let joined_ids = unmatched.map(|_| new.iter().map(&id).collect::<HashSet<_>>());
    old[unmatched.unwrap_or(old.len())..]
        .iter()
        .filter_map(move |room| {
            let old_id = id(room);
            (!joined_ids.as_ref()?.contains(old_id)).then_some(old_id)
        })
}

#[cfg(test)]
mod tests {
    use super::{has_removed_room, removed_room_ids};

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
                let missing = old.iter().copied().filter(|id| !new.contains(id));
                assert!(
                    removed_room_ids(old, new, |id| id).eq(missing),
                    "{old:?} → {new:?}"
                );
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
            let missing = [old[size / 4], old[size / 2], old[size - 1]];
            revoked.retain(|id| !missing.contains(id));
            for new in [&old, &changed, &reordered, &revoked] {
                assert_eq!(has_removed_room(&old, new, |id| id), original(&old, new));
                assert!(
                    removed_room_ids(&old, new, |id| id)
                        .eq(old.iter().copied().filter(|id| !new.contains(id)))
                );
            }
        }
    }
}
