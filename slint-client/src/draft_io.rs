use crate::workspace::{Destination, Draft};
use local_state::{Error, LocalState};
use std::{
    collections::{HashMap, hash_map::Entry},
    io::ErrorKind,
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
    StopAndSave(Sender<bool>),
    Discard,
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
        self.request_discard();
        drop(self.thread.take());
    }

    fn request_discard(&self) {
        // A Stop queued behind a Fence cannot cancel that Fence. Revoke
        // permission to publish before waking the writer.
        self.discard.store(true, Ordering::Release);
        let _ = self.work.send(Work::Discard);
    }

    pub fn finish(mut self, mode: ExitMode) -> bool {
        self.stop(mode)
    }

    fn stop(&mut self, mode: ExitMode) -> bool {
        let Some(thread) = self.thread.take() else {
            return true;
        };
        if mode == ExitMode::DiscardUnwritten {
            self.request_discard();
            return thread.join().is_ok();
        }
        let (complete, result) = mpsc::channel();
        let done =
            self.work.send(Work::StopAndSave(complete)).is_ok() && result.recv().unwrap_or(false);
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
    lock_busy: bool,
}

#[derive(Clone, Copy)]
enum WriteMode {
    Cancellable,
    FinalSave,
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

    fn flush(&mut self, store: &mut LocalState, discard: &AtomicBool, mode: WriteMode) -> bool {
        self.lock_busy = false;
        let lock_busy = &mut self.lock_busy;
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
            let permit = || !discard.load(Ordering::Acquire);
            let mut write = |text: &str| match mode {
                WriteMode::Cancellable => store.try_set_draft(&key.room, root, text, permit),
                // A terminal Save consumes the writer. There is no later
                // Discard through that owner, so preserve the shutdown drain.
                WriteMode::FinalSave => store.set_draft(&key.room, root, text).map(|()| true),
            };
            let result = write(first).and_then(|written| {
                if written && *first != last.text && permit() {
                    write(&last.text).map(|_| ())
                } else {
                    Ok(())
                }
            });
            if matches!(result, Err(Error::AccountErased)) {
                *erased = true;
            }
            if matches!(&result, Err(Error::DraftIo(err)) if err.kind() == ErrorKind::WouldBlock) {
                *lock_busy = true;
            }
            result.is_err()
        });
        self.pending.is_empty()
    }

    fn fence(&mut self, store: &mut LocalState, discard: &AtomicBool) -> DraftFence {
        let saved = self.flush(store, discard, WriteMode::Cancellable);
        if discard.load(Ordering::Acquire) {
            DraftFence::Retry
        } else if saved {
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

    fn retry_after_lock(&self) -> Option<Instant> {
        self.lock_busy.then(|| Instant::now() + WRITE_DELAY)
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
                    if !batch.flush(store, discard, WriteMode::Cancellable) && !batch.lock_busy {
                        report();
                    }
                    deadline = batch.retry_after_lock();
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
                if !batch.flush(store, discard, WriteMode::Cancellable) && !batch.lock_busy {
                    report();
                }
                deadline = batch.retry_after_lock();
            }
            Ok(Work::Fence(ready)) => {
                let _ = ready.send(batch.fence(store, discard));
                deadline = batch.retry_after_lock();
            }
            Ok(Work::StopAndSave(ready)) => {
                let _ = ready.send(batch.flush(store, discard, WriteMode::FinalSave));
                return;
            }
            Ok(Work::Discard) => return,
            Err(RecvTimeoutError::Disconnected) => {
                let _ = batch.flush(store, discard, WriteMode::FinalSave);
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
    fn contended_fence_retries_and_discard_revokes_a_queued_save() {
        const WAIT: Duration = Duration::from_secs(5);
        for mode in [ExitMode::DiscardUnwritten, ExitMode::Save] {
            let root = tempfile::tempdir().unwrap();
            let open =
                || LocalState::open_at(root.path(), "https://example.invalid", "viewer").unwrap();
            open().set_draft("room", None, "saved draft").unwrap();
            let writer = DraftWriter::start(open(), || {}).unwrap();
            let lock = std::fs::File::options()
                .read(true)
                .write(true)
                .open(root.path().join("drafts-v1/.updates.lock"))
                .unwrap();
            lock.lock().unwrap();
            assert!(writer.edit(
                Destination {
                    room: "room".into(),
                    root: None
                },
                draft("new draft", 1),
            ));
            let first_fence = writer.request_fence().unwrap();
            assert!(matches!(
                first_fence.recv_timeout(WAIT),
                Ok(DraftFence::Retry)
            ));

            let resume = writer.pause();
            let queued_fence = writer.request_fence().unwrap();
            if mode == ExitMode::DiscardUnwritten {
                let discarded = Arc::clone(&writer.discard);
                let (stopped, outcome) = mpsc::channel();
                let stop = thread::spawn(move || {
                    let _ = stopped.send(writer.finish(ExitMode::DiscardUnwritten));
                });
                let deadline = Instant::now() + WAIT;
                while !discarded.load(Ordering::Acquire) {
                    assert!(
                        Instant::now() < deadline,
                        "Discard did not revoke publication"
                    );
                    thread::yield_now();
                }
                // Discard can end the worker as soon as the pause is released.
                let _ = resume.send(());
                assert_eq!(
                    outcome.recv_timeout(WAIT),
                    Ok(true),
                    "Discard waited for the storage lock"
                );
                stop.join().unwrap();
                drop(lock);
                assert!(!matches!(queued_fence.try_recv(), Ok(DraftFence::Saved)));
                assert_eq!(open().try_draft("room", None).unwrap(), "saved draft");
            } else {
                drop(lock);
                resume.send(()).unwrap();
                assert!(matches!(
                    queued_fence.recv_timeout(WAIT),
                    Ok(DraftFence::Saved)
                ));
                assert!(writer.finish(ExitMode::Save));
                assert_eq!(open().try_draft("room", None).unwrap(), "new draft");
            }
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
