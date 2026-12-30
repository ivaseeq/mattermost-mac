use crate::workspace::{Destination, Draft};
use local_state::{Error, LocalState};
use std::{
    collections::{HashMap, hash_map::Entry},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const WRITE_DELAY: Duration = Duration::from_millis(160);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExitMode {
    Save,
    DiscardUnwritten,
}

pub(crate) enum DraftFence {
    Saved,
    Retry,
    AccountErased(HashMap<Destination, Draft>),
}

enum Work {
    Edit(Destination, Draft),
    Emoji(Vec<&'static str>),
    Remember(Destination),
    #[cfg(test)]
    Pause(Receiver<()>),
    Flush,
    Fence(Sender<DraftFence>),
    Stop(ExitMode, Sender<bool>),
}

pub(crate) struct DraftWriter {
    work: Sender<Work>,
    thread: Option<JoinHandle<()>>,
    discard: Arc<AtomicBool>,
}

impl DraftWriter {
    pub fn start(
        mut store: LocalState,
        report: impl Fn() + Send + 'static,
    ) -> std::io::Result<Self> {
        let (work, incoming) = mpsc::channel();
        let discard = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&discard);
        let thread = thread::Builder::new()
            .name("postroom-draft-io".into())
            .spawn(move || write_drafts(&mut store, incoming, report, &stopped))?;
        Ok(Self {
            work,
            thread: Some(thread),
            discard,
        })
    }

    pub fn edit(&self, key: Destination, draft: Draft) -> bool {
        self.work.send(Work::Edit(key, draft)).is_ok()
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
        self.request_fence()
            .is_some_and(|result| matches!(result.recv(), Ok(DraftFence::Saved)))
    }

    pub(crate) fn request_fence(&self) -> Option<Receiver<DraftFence>> {
        let (complete, result) = mpsc::channel();
        self.work.send(Work::Fence(complete)).ok().map(|()| result)
    }

    pub(crate) fn discard_without_waiting(mut self) {
        self.discard.store(true, Ordering::Release);
        let (complete, _) = mpsc::channel();
        let _ = self
            .work
            .send(Work::Stop(ExitMode::DiscardUnwritten, complete));
        drop(self.thread.take());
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
    pending: HashMap<Destination, (String, Draft)>,
    erased: bool,
}

impl Batch {
    fn insert(&mut self, key: Destination, draft: Draft) {
        match self.pending.entry(key) {
            Entry::Occupied(mut entry) => entry.get_mut().1 = draft,
            Entry::Vacant(entry) => {
                entry.insert((draft.text.clone(), draft));
            }
        }
    }

    fn flush(&mut self, store: &mut LocalState, discard: &AtomicBool) -> bool {
        let erased = &mut self.erased;
        self.pending.retain(|key, (first, last)| {
            if discard.load(Ordering::Acquire) {
                return false;
            }
            if *erased {
                return true;
            }
            let root = key.root.as_deref();
            // Retain the first distinct edit so A → B → A still records an
            // intervening edit after a pending send was persisted.
            let result = store.set_draft(&key.room, root, first).and_then(|()| {
                if *first == last.text || discard.load(Ordering::Acquire) {
                    Ok(())
                } else {
                    store.set_draft(&key.room, root, &last.text)
                }
            });
            if matches!(result, Err(Error::AccountErased)) {
                *erased = true;
            }
            result.is_err()
        });
        self.pending.is_empty()
    }

    fn fence(&mut self, store: &mut LocalState, discard: &AtomicBool) -> DraftFence {
        if self.flush(store, discard) {
            DraftFence::Saved
        } else if self.erased {
            DraftFence::AccountErased(
                self.pending
                    .iter()
                    .map(|(key, (_, draft))| (key.clone(), draft.clone()))
                    .collect(),
            )
        } else {
            DraftFence::Retry
        }
    }
}

fn write_drafts(
    store: &mut LocalState,
    incoming: Receiver<Work>,
    report: impl Fn(),
    discard: &AtomicBool,
) {
    let mut batch = Batch::default();
    let mut deadline: Option<Instant> = None;
    loop {
        let next = match deadline {
            Some(deadline) => {
                incoming.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            }
            None => incoming.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        if discard.load(Ordering::Acquire) {
            return;
        }
        match next {
            Ok(Work::Edit(key, draft)) => {
                batch.insert(key, draft);
                // Bound time to disk even during uninterrupted typing.
                deadline.get_or_insert_with(|| Instant::now() + WRITE_DELAY);
                if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    if !batch.flush(store, discard) {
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
                if !batch.flush(store, discard) {
                    report();
                }
                deadline = None;
            }
            Ok(Work::Fence(ready)) => {
                let _ = ready.send(batch.fence(store, discard));
                deadline = None;
            }
            Ok(Work::Stop(mode, ready)) => {
                let _ =
                    ready.send(mode == ExitMode::DiscardUnwritten || batch.flush(store, discard));
                return;
            }
            Err(RecvTimeoutError::Disconnected) => {
                let _ = batch.flush(store, discard);
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(text: &str, edit: u64) -> Draft {
        Draft {
            text: text.into(),
            edit,
        }
    }

    #[test]
    fn discarding_a_paused_writer_skips_queued_edits() {
        let root = tempfile::tempdir().unwrap();
        let open =
            || LocalState::open_at(root.path(), "https://example.invalid", "viewer").unwrap();
        open().set_draft("room", None, "saved draft").unwrap();
        let mut writer = DraftWriter::start(open(), || {}).unwrap();
        let thread = writer.thread.take().unwrap();
        let release = writer.pause();
        assert!(writer.edit(
            Destination {
                room: "room".into(),
                root: None
            },
            draft("queued draft", 1),
        ));
        writer.discard_without_waiting();
        let _ = release.send(());
        thread.join().unwrap();
        assert_eq!(open().try_draft("room", None).unwrap(), "saved draft");
    }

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
                draft("last edit", 1)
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
        batch.insert(key.clone(), draft("intermediate", 1));
        batch.insert(key.clone(), draft("submitted", 2));
        assert_eq!(
            batch.pending[&key],
            ("intermediate".into(), draft("submitted", 2))
        );
    }
}
