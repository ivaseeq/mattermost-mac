use crate::workspace::Destination;
use local_state::LocalState;
use std::{
    collections::HashMap,
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const WRITE_DELAY: Duration = Duration::from_millis(160);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExitMode {
    Save,
    DiscardUnwritten,
}

enum Work {
    Edit(Destination, String),
    Emoji(Vec<&'static str>),
    Remember(Destination),
    #[cfg(test)]
    Pause(Receiver<()>),
    Flush,
    Fence(Sender<bool>),
    Stop(ExitMode, Sender<bool>),
}

pub(crate) struct DraftWriter {
    work: Sender<Work>,
    thread: Option<JoinHandle<()>>,
}

impl DraftWriter {
    pub fn start(
        mut store: LocalState,
        report: impl Fn() + Send + 'static,
    ) -> std::io::Result<Self> {
        let (work, incoming) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("postroom-draft-io".into())
            .spawn(move || write_drafts(&mut store, incoming, report))?;
        Ok(Self {
            work,
            thread: Some(thread),
        })
    }

    pub fn edit(&self, key: Destination, text: String) -> bool {
        self.work.send(Work::Edit(key, text)).is_ok()
    }

    pub fn flush(&self) {
        let _ = self.work.send(Work::Flush);
    }

    pub fn remember(&self, key: Destination) {
        let _ = self.work.send(Work::Remember(key));
    }

    pub fn record_emoji(&self, glyphs: &[&'static str]) {
        let _ = self.work.send(Work::Emoji(glyphs.to_vec()));
    }

    #[cfg(test)]
    pub fn pause(&self) -> Sender<()> {
        let (resume, gate) = mpsc::channel();
        self.work.send(Work::Pause(gate)).unwrap();
        resume
    }

    pub fn fence(&self) -> bool {
        let (complete, result) = mpsc::channel();
        self.work.send(Work::Fence(complete)).is_ok() && result.recv().unwrap_or(false)
    }

    pub fn finish(mut self, mode: ExitMode) -> bool {
        self.stop(mode)
    }

    fn stop(&mut self, mode: ExitMode) -> bool {
        let Some(thread) = self.thread.take() else {
            return true;
        };
        let (complete, result) = mpsc::channel();
        let done =
            self.work.send(Work::Stop(mode, complete)).is_ok() && result.recv().unwrap_or(false);
        thread.join().is_ok() && done
    }
}

impl Drop for DraftWriter {
    fn drop(&mut self) {
        let _ = self.stop(ExitMode::Save);
    }
}

#[derive(Default)]
struct Batch {
    pending: HashMap<Destination, (String, String)>,
}

impl Batch {
    fn insert(&mut self, key: Destination, text: String) {
        self.pending
            .entry(key)
            .and_modify(|(_, last)| *last = text.clone())
            .or_insert_with(|| (text.clone(), text));
    }

    fn flush(&mut self, store: &mut LocalState) -> bool {
        self.pending.retain(|key, (first, last)| {
            let root = key.root.as_deref();
            // Retain the first distinct edit so A → B → A still records an
            // intervening edit after a pending send was persisted.
            store.set_draft(&key.room, root, first).is_err()
                || (first != last && store.set_draft(&key.room, root, last).is_err())
        });
        self.pending.is_empty()
    }
}

fn write_drafts(store: &mut LocalState, incoming: Receiver<Work>, report: impl Fn()) {
    let mut batch = Batch::default();
    let mut deadline: Option<Instant> = None;
    loop {
        let next = match deadline {
            Some(deadline) => {
                incoming.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            }
            None => incoming.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match next {
            Ok(Work::Edit(key, text)) => {
                batch.insert(key, text);
                // Bound time to disk even during uninterrupted typing.
                deadline.get_or_insert_with(|| Instant::now() + WRITE_DELAY);
                if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    if !batch.flush(store) {
                        report();
                    }
                    deadline = None;
                }
            }
            Ok(Work::Remember(key)) => {
                let _ = store.remember_draft_destination(&key.room, key.root.as_deref());
            }
            Ok(Work::Emoji(glyphs)) => {
                // Picker history is best effort. Failure here cannot turn a
                // confirmed message into a draft storage failure.
                let _ = store.record_recent_emoji(&glyphs);
            }
            #[cfg(test)]
            Ok(Work::Pause(gate)) => {
                let _ = gate.recv();
            }
            Ok(Work::Flush) | Err(RecvTimeoutError::Timeout) => {
                if !batch.flush(store) {
                    report();
                }
                deadline = None;
            }
            Ok(Work::Fence(ready)) => {
                let _ = ready.send(batch.flush(store));
                deadline = None;
            }
            Ok(Work::Stop(mode, ready)) => {
                let _ = ready.send(mode == ExitMode::DiscardUnwritten || batch.flush(store));
                return;
            }
            Err(RecvTimeoutError::Disconnected) => {
                let _ = batch.flush(store);
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quitting_without_saving_does_not_retry_a_failed_batch_after_storage_recovers() {
        for mode in [ExitMode::DiscardUnwritten, ExitMode::Save] {
            let base = tempfile::tempdir().unwrap();
            let path = base.path().join("current");
            let held = base.path().join("held");
            let mut store = LocalState::open_at(&path, "https://example.invalid", "me").unwrap();
            store.set_draft("room", None, "already saved").unwrap();
            let writer = DraftWriter::start(store, || {}).unwrap();
            std::fs::rename(&path, &held).unwrap();
            std::fs::write(&path, b"not available").unwrap();
            assert!(writer.edit(
                Destination {
                    room: "room".into(),
                    root: None
                },
                "last edit".into()
            ));
            assert!(!writer.fence());
            std::fs::remove_file(&path).unwrap();
            std::fs::rename(&held, &path).unwrap();
            assert!(writer.finish(mode));
            let store = LocalState::open_at(&path, "https://example.invalid", "me").unwrap();
            assert_eq!(
                store.draft("room", None),
                if mode == ExitMode::Save {
                    "last edit"
                } else {
                    "already saved"
                }
            );
        }
    }

    #[test]
    fn batches_keep_first_and_final_edit_even_if_it_returns_to_sent_text() {
        let key = Destination {
            room: "room".into(),
            root: None,
        };
        let mut batch = Batch::default();
        batch.insert(key.clone(), "intermediate".into());
        batch.insert(key.clone(), "submitted".into());
        assert_eq!(
            batch.pending[&key],
            ("intermediate".into(), "submitted".into())
        );
    }
}
