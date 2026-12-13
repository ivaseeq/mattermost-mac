use std::{
    collections::{HashSet, VecDeque},
    path::PathBuf,
};

pub(super) fn prepare(
    paths: Vec<PathBuf>,
    remaining: usize,
) -> Result<(VecDeque<PathBuf>, usize), ()> {
    let mut seen = HashSet::new();
    let mut ready = VecDeque::new();
    let mut duplicates = 0;
    for path in &paths {
        if !seen.insert(path) {
            duplicates += 1;
        } else if ready.len() == remaining {
            return Err(());
        } else {
            ready.push_back(path.clone());
        }
    }
    Ok((ready, duplicates))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_order_and_names_without_counting_duplicate_paths_twice() {
        let first = PathBuf::from("/fixture/Résumé one.txt");
        let second = PathBuf::from("/fixture/other/Résumé one.txt");
        let (paths, duplicates) =
            prepare(vec![first.clone(), first.clone(), second.clone()], 2).unwrap();
        assert_eq!(paths, [first, second]);
        assert_eq!(duplicates, 1);
    }

    #[test]
    fn refuses_the_whole_selection_if_unique_paths_exceed_remaining_slots() {
        assert!(prepare(vec!["one".into(), "two".into()], 1).is_err());
        assert!(prepare(vec!["one".into()], 0).is_err());
    }
}
