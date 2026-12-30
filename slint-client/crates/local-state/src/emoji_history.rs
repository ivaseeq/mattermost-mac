use crate::{
    Error, LocalState, Result,
    drafts::{persist_file, sync_directory},
};
use std::{
    fs::File,
    io::{self, Read, Write},
    path::Path,
};
use tempfile::NamedTempFile;

pub const RECENT_EMOJI_LIMIT: usize = 6;
const HISTORY_FILE: &str = "recent-emoji-v1.json";
const MAX_RECORD_BYTES: u64 = 1024;

impl LocalState {
    pub fn recent_emoji(&self) -> Result<Vec<String>> {
        let _lock = self.lock_active()?;
        read_history(&self.directory.join(HISTORY_FILE))
    }

    /// Project the picker order immediately while the writer waits for disk.
    pub fn merged_recent_emoji(previous: &[String], glyphs: &[&str]) -> Vec<String> {
        let mut next = Vec::with_capacity(RECENT_EMOJI_LIMIT);
        for glyph in glyphs
            .iter()
            .copied()
            .chain(previous.iter().map(String::as_str))
        {
            if !next.iter().any(|known| known == glyph) {
                next.push(glyph.to_owned());
                if next.len() == RECENT_EMOJI_LIMIT {
                    break;
                }
            }
        }
        next
    }

    /// Move the supplied standard glyphs to the front in newest-first order.
    /// Merge against disk under the account generation lock.
    pub fn record_recent_emoji(&self, glyphs: &[&str]) -> Result<Vec<String>> {
        if glyphs.len() > RECENT_EMOJI_LIMIT || !glyphs.iter().all(|glyph| valid_glyph(glyph)) {
            return Err(Error::InvalidLocalRecord);
        }
        let _lock = self.lock_active()?;
        let path = self.directory.join(HISTORY_FILE);
        let previous = read_history(&path)?;
        let next = Self::merged_recent_emoji(&previous, glyphs);
        if next != previous {
            let mut pending = NamedTempFile::new_in(&self.directory)?;
            let bytes = serde_json::to_vec(&next).map_err(|_| Error::InvalidLocalRecord)?;
            pending.write_all(&bytes)?;
            persist_file(pending, &path)?;
            sync_directory(&self.directory)?;
        }
        Ok(next)
    }
}

fn valid_glyph(value: &str) -> bool {
    value.len() <= 64
        && !value.is_ascii()
        && value.chars().all(|ch| {
            !ch.is_control()
                && !ch.is_whitespace()
                && (!ch.is_ascii() || ch.is_ascii_digit() || matches!(ch, '*' | '#'))
        })
}

fn read_history(path: &Path) -> Result<Vec<String>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    let mut bytes = Vec::new();
    file.take(MAX_RECORD_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return Err(Error::InvalidLocalRecord);
    }
    let entries: Vec<String> =
        serde_json::from_slice(&bytes).map_err(|_| Error::InvalidLocalRecord)?;
    if entries.len() > RECENT_EMOJI_LIMIT || !entries.iter().all(|glyph| valid_glyph(glyph)) {
        return Err(Error::InvalidLocalRecord);
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_emoji_merges_under_the_account_lock_and_keeps_six_unique_glyphs() {
        let base = tempfile::tempdir().unwrap();
        let open = |server, account| LocalState::open_at(base.path(), server, account).unwrap();
        let server = "https://a.example/install/";
        let first = open(server, "member");
        let second = open(server, "member");
        assert!(first.recent_emoji().unwrap().is_empty());
        first
            .record_recent_emoji(&["👍", "🚀", "🦀", "❤️", "🎉", "👀"])
            .unwrap();
        assert_eq!(
            second.record_recent_emoji(&["🎉", "🎉", "👩‍💻"]).unwrap(),
            ["🎉", "👩‍💻", "👍", "🚀", "🦀", "❤️"]
        );
        assert_eq!(
            open(server, "member").recent_emoji().unwrap(),
            second.recent_emoji().unwrap()
        );
        assert!(
            open(server, "someone-else")
                .recent_emoji()
                .unwrap()
                .is_empty()
        );
        assert!(
            open("https://a.example/other/", "member")
                .recent_emoji()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn emoji_history_rejects_text_and_retired_accounts_cannot_write() {
        let base = tempfile::tempdir().unwrap();
        let open = || LocalState::open_at(base.path(), "https://a.example/", "person").unwrap();
        let mut store = open();
        let stale = open();
        assert!(matches!(
            store.record_recent_emoji(&[":hidden-custom:"]),
            Err(Error::InvalidLocalRecord)
        ));
        assert!(matches!(
            store.record_recent_emoji(&["text 🚀"]),
            Err(Error::InvalidLocalRecord)
        ));
        store.record_recent_emoji(&["🚀"]).unwrap();
        store.erase_account().unwrap();
        let current = open();
        assert!(matches!(
            stale.record_recent_emoji(&["🎉"]),
            Err(Error::AccountErased)
        ));
        assert!(current.recent_emoji().unwrap().is_empty());
    }
}
