use crate::workspace::{Destination, Draft};
use local_state::{Error, LocalState};
use std::{
    collections::{HashMap, hash_map::Entry},
    future::Future,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const WRITE_DELAY: Duration = Duration::from_millis(160);
const FENCE_LOCK_RETRY_DELAY: Duration = Duration::from_millis(5);
const FENCE_LOCK_RETRIES: usize = 6;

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

/// One publication permission for the accounts owned by a dispatcher.
#[derive(Clone, Default)]
pub(crate) struct DraftPublication(Arc<AtomicBool>);

tokio::task_local! {
    static MANAGED_PUBLICATION: DraftPublication;
}

impl DraftPublication {
    pub(crate) fn revoke(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub(crate) async fn scope<F: Future>(self, future: F) -> F::Output {
        MANAGED_PUBLICATION.scope(self, future).await
    }

    pub(crate) fn sync_scope<T>(&self, action: impl FnOnce() -> T) -> T {
        MANAGED_PUBLICATION.sync_scope(self.clone(), action)
    }
}

#[derive(Default)]
struct WriterDiscard {
    local: AtomicBool,
    managed: OnceLock<DraftPublication>,
}

impl WriterDiscard {
    fn revoked(&self) -> bool {
        self.local.load(Ordering::Acquire)
            || self
                .managed
                .get()
                .is_some_and(|gate| gate.0.load(Ordering::Acquire))
    }
}

enum Work {
    Edit(Destination, Draft),
    Emoji(Vec<&'static str>),
    Remember(Destination),
    #[cfg(test)]
    Pause(Receiver<()>),
    #[cfg(test)]
    ObserveDebounce(Sender<bool>),
    #[cfg(test)]
    OnFenceContention(Box<dyn FnOnce() + Send>, FenceTrace),
    Flush,
    Fence(Sender<DraftFence>, Option<Instant>),
    StopAndSave(Sender<bool>),
    Discard,
}

#[cfg(test)]
#[derive(Clone, Debug, Default)]
pub(crate) struct FenceTrace {
    marks: Arc<std::sync::Mutex<Vec<(&'static str, Instant)>>>,
}

#[cfg(test)]
impl FenceTrace {
    fn mark(&self, phase: &'static str, at: Instant) {
        self.marks.lock().unwrap().push((phase, at));
    }

    pub(crate) fn timing(&self) -> Vec<(&'static str, i128)> {
        let marks = self.marks.lock().unwrap();
        let Some((_, deadline)) = marks.first() else {
            return Vec::new();
        };
        marks
            .iter()
            .map(|&(phase, at)| {
                let offset = at.saturating_duration_since(*deadline).as_micros() as i128
                    - deadline.saturating_duration_since(at).as_micros() as i128;
                (phase, offset)
            })
            .collect()
    }
}

pub(crate) struct DraftWriter {
    work: Sender<Work>,
    thread: Option<JoinHandle<()>>,
    discard: Arc<WriterDiscard>,
}

impl DraftWriter {
    pub fn start(
        mut store: LocalState,
        report: impl Fn() + Send + 'static,
    ) -> std::io::Result<Self> {
        let (work, incoming) = mpsc::channel();
        let discard = Arc::new(WriterDiscard::default());
        if let Ok(publication) = MANAGED_PUBLICATION.try_with(Clone::clone) {
            let _ = discard.managed.set(publication);
        }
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

    pub(crate) fn bind_publication(&self, publication: &DraftPublication) {
        let _ = self.discard.managed.set(publication.clone());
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

    #[cfg(test)]
    pub(crate) fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }

    pub fn fence(&self) -> bool {
        self.request_fence()
            .is_some_and(|result| matches!(result.recv(), Ok(DraftFence::Saved)))
    }

    pub(crate) fn request_fence(&self) -> Option<Receiver<DraftFence>> {
        self.enqueue_fence(None)
    }

    pub(crate) fn request_fence_until(&self, deadline: Instant) -> Option<Receiver<DraftFence>> {
        self.enqueue_fence(Some(deadline))
    }

    fn enqueue_fence(&self, deadline: Option<Instant>) -> Option<Receiver<DraftFence>> {
        let (complete, result) = mpsc::channel();
        self.work
            .send(Work::Fence(complete, deadline))
            .ok()
            .map(|()| result)
    }

    #[cfg(test)]
    pub(crate) fn on_fence_contention(&self, action: impl FnOnce() + Send + 'static) -> FenceTrace {
        let trace = FenceTrace::default();
        assert!(
            self.work
                .send(Work::OnFenceContention(Box::new(action), trace.clone()))
                .is_ok()
        );
        trace
    }

    pub(crate) fn discard_without_waiting(mut self) {
        self.request_discard();
        drop(self.thread.take());
    }

    fn request_discard(&self) {
        // A Stop queued behind a Fence cannot cancel that Fence. Revoke
        // permission to publish before waking the writer.
        self.discard.local.store(true, Ordering::Release);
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
    other_failure: bool,
    #[cfg(test)]
    on_fence_contention: Option<(Box<dyn FnOnce() + Send>, FenceTrace)>,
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

    fn flush(&mut self, store: &mut LocalState, discard: &WriterDiscard, mode: WriteMode) -> bool {
        self.flush_while(store, discard, mode, || true)
            .unwrap_or(false)
    }

    fn flush_while(
        &mut self,
        store: &mut LocalState,
        discard: &WriterDiscard,
        mode: WriteMode,
        mut can_start: impl FnMut() -> bool,
    ) -> Option<bool> {
        self.lock_busy = false;
        self.other_failure = false;
        let lock_busy = &mut self.lock_busy;
        let other_failure = &mut self.other_failure;
        let erased = &mut self.erased;
        let mut interrupted = false;
        self.pending.retain(|key, (first, last)| {
            if discard.revoked() {
                return false;
            }
            if *erased || interrupted {
                return true;
            }
            if !can_start() {
                interrupted = true;
                return true;
            }
            let root = key.root.as_deref();
            // Retain the first distinct edit so A → B → A still records an
            // intervening edit after a pending send was persisted.
            let permit = || !discard.revoked();
            let mut write = |text: &str| match mode {
                WriteMode::Cancellable => {
                    store.try_set_draft_with_lock_status(&key.room, root, text, permit)
                }
                // A terminal Save consumes the writer. There is no later
                // Discard through that owner, so preserve the shutdown drain.
                WriteMode::FinalSave => store.set_draft(&key.room, root, text).map(|()| true),
            };
            let mut result = write(first);
            if matches!(result, Ok(true)) && *first != last.text && permit() {
                // This first edit is already durable. A later write must not
                // publish the older text again.
                first.clone_from(&last.text);
                if !can_start() {
                    interrupted = true;
                    return true;
                }
                result = write(first);
            }
            if matches!(result, Err(Error::AccountErased)) {
                *erased = true;
            }
            if matches!(&result, Err(Error::DraftLockBusy)) {
                *lock_busy = true;
            } else if result.is_err() {
                *other_failure = true;
            }
            result.is_err()
        });
        (!interrupted).then_some(self.pending.is_empty())
    }

    fn fence(
        &mut self,
        store: &mut LocalState,
        discard: &WriterDiscard,
        deadline: Option<Instant>,
    ) -> Option<DraftFence> {
        #[cfg(test)]
        let (mut on_contention, trace) = deadline
            .and_then(|_| self.on_fence_contention.take())
            .map_or((None, None), |(action, trace)| (Some(action), Some(trace)));
        #[cfg(test)]
        if let Some(trace) = &trace {
            trace.mark("deadline", deadline.unwrap());
        }
        #[cfg(test)]
        let mark = |phase| {
            if let Some(trace) = &trace {
                trace.mark(phase, Instant::now());
            }
        };
        #[cfg(test)]
        mark("writer dequeued fence");
        // The controller's deadline includes time spent in the writer queue.
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return None;
        }
        let can_start = || deadline.is_none_or(|deadline| Instant::now() < deadline);
        let initial = self.flush_while(store, discard, WriteMode::Cancellable, can_start);
        #[cfg(test)]
        mark(if initial.is_some() {
            "initial flush returned"
        } else {
            "initial flush interrupted by deadline"
        });
        let mut saved = initial?;
        if let Some(deadline) = deadline {
            for _ in 0..FENCE_LOCK_RETRIES {
                if saved
                    || !self.only_lock_contention()
                    || discard.revoked()
                    || deadline.saturating_duration_since(Instant::now()) <= FENCE_LOCK_RETRY_DELAY
                {
                    break;
                }
                #[cfg(test)]
                if let Some(action) = on_contention.take() {
                    mark("lock contention observed");
                    action();
                    mark("lock release returned");
                }
                thread::sleep(FENCE_LOCK_RETRY_DELAY);
                #[cfg(test)]
                mark("backoff returned");
                if Instant::now() >= deadline {
                    return None;
                }
                if discard.revoked() {
                    break;
                }
                #[cfg(test)]
                mark("retry flush started");
                let retry = self.flush_while(store, discard, WriteMode::Cancellable, can_start);
                #[cfg(test)]
                mark(if retry.is_some() {
                    "retry flush returned"
                } else {
                    "retry flush interrupted by deadline"
                });
                saved = retry?;
            }
        }
        #[cfg(test)]
        if !saved {
            eprintln!(
                "CheckDrafts: writer flush failed (lock_busy={})",
                self.lock_busy
            );
        }
        #[cfg(test)]
        mark("writer returning fence result");
        Some(if discard.revoked() {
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
        })
    }

    fn only_lock_contention(&self) -> bool {
        self.lock_busy && !self.other_failure && !self.erased
    }

    fn retry_after_lock(&self) -> Option<Instant> {
        self.lock_busy.then(|| Instant::now() + WRITE_DELAY)
    }

    fn finish(&mut self, store: &mut LocalState, discard: &WriterDiscard) -> bool {
        if discard.managed.get().is_none() {
            return self.flush(store, discard, WriteMode::FinalSave);
        }
        // A managed owner can still be revoked while its final drain is
        // waiting for storage. Keep checking at the publication boundary.
        loop {
            let saved = self.flush(store, discard, WriteMode::Cancellable);
            if discard.revoked() || !self.lock_busy {
                return saved && !discard.revoked();
            }
            thread::sleep(WRITE_DELAY);
        }
    }
}

fn write_drafts(
    store: &mut LocalState,
    incoming: Receiver<Work>,
    report: impl Fn(),
    discard: &WriterDiscard,
) {
    let mut batch = Batch::default();
    let mut deadline: Option<Instant> = None;
    #[cfg(test)]
    let mut observe_debounce = None;
    loop {
        let next = match deadline {
            Some(deadline) => {
                incoming.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            }
            None => incoming.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        if discard.revoked() {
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
            #[cfg(test)]
            Ok(Work::ObserveDebounce(observer)) => {
                observe_debounce = Some(observer);
            }
            #[cfg(test)]
            Ok(Work::OnFenceContention(action, trace)) => {
                batch.on_fence_contention = Some((action, trace));
            }
            _flush @ (Ok(Work::Flush) | Err(RecvTimeoutError::Timeout)) => {
                let saved = batch.flush(store, discard, WriteMode::Cancellable);
                if !saved && !batch.lock_busy {
                    report();
                }
                deadline = batch.retry_after_lock();
                #[cfg(test)]
                if matches!(_flush, Err(RecvTimeoutError::Timeout))
                    && let Some(observer) = &observe_debounce
                {
                    let _ = observer.send(saved);
                }
            }
            Ok(Work::Fence(ready, fence_deadline)) => {
                let result = batch.fence(store, discard, fence_deadline);
                // A fence that runs out of time does not consume the
                // pending edits' ordinary autosave.
                if result.is_some() {
                    deadline = batch.retry_after_lock();
                }
                let _ = ready.send(result.unwrap_or(DraftFence::Retry));
            }
            Ok(Work::StopAndSave(ready)) => {
                let _ = ready.send(batch.finish(store, discard));
                return;
            }
            Ok(Work::Discard) => return,
            Err(RecvTimeoutError::Disconnected) => {
                let _ = batch.finish(store, discard);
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
    fn a_mixed_fence_failure_does_not_retry_the_batch() {
        let root = tempfile::tempdir().unwrap();
        let mut store =
            LocalState::open_at(root.path(), "https://example.invalid", "viewer").unwrap();
        store.set_draft("room", None, "saved draft").unwrap();
        let lock = std::fs::File::options()
            .read(true)
            .write(true)
            .open(root.path().join("drafts-v1/.updates.lock"))
            .unwrap();
        lock.lock().unwrap();
        assert!(matches!(
            store.try_set_draft_with_lock_status("room", None, "pending", || true),
            Err(Error::DraftLockBusy)
        ));
        assert!(matches!(
            store.try_set_draft("room", None, "pending", || true),
            Err(Error::DraftIo(error)) if error.kind() == std::io::ErrorKind::WouldBlock
        ));
        let valid = Destination {
            room: "room".into(),
            root: None,
        };
        let invalid = Destination {
            room: "".into(),
            root: None,
        };
        let mut batch = Batch::default();
        batch.insert(valid.clone(), draft("pending", 1));
        batch.insert(invalid.clone(), draft("invalid scope", 2));
        batch.on_fence_contention = Some((
            Box::new(|| panic!("mixed errors must refuse retry")),
            FenceTrace::default(),
        ));
        assert!(matches!(
            batch.fence(
                &mut store,
                &WriterDiscard::default(),
                Some(Instant::now() + Duration::from_millis(100))
            ),
            Some(DraftFence::Retry)
        ));
        assert!(batch.lock_busy && batch.other_failure);
        assert!(!batch.only_lock_contention());
        assert_eq!(batch.pending[&valid].1.text, "pending");
        assert_eq!(batch.pending[&invalid].1.text, "invalid scope");
        drop(lock);
        assert_eq!(store.try_draft("room", None).unwrap(), "saved draft");
    }

    #[test]
    fn discard_during_fence_contention_does_not_publish_after_release() {
        let root = tempfile::tempdir().unwrap();
        let open =
            || LocalState::open_at(root.path(), "https://example.invalid", "viewer").unwrap();
        open().set_draft("room", None, "saved draft").unwrap();
        let writer = DraftWriter::start(open(), || {}).unwrap();
        let publication = DraftPublication::default();
        writer.bind_publication(&publication);
        let lock = std::fs::File::options()
            .read(true)
            .write(true)
            .open(root.path().join("drafts-v1/.updates.lock"))
            .unwrap();
        lock.lock().unwrap();
        let (observed, contention) = mpsc::channel();
        writer.on_fence_contention(move || {
            publication.revoke();
            drop(lock);
            observed.send(()).unwrap();
        });
        assert!(writer.edit(
            Destination {
                room: "room".into(),
                root: None
            },
            draft("unpublished", 1),
        ));
        let fence = writer
            .request_fence_until(Instant::now() + Duration::from_millis(100))
            .unwrap();
        contention.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(
            fence.recv_timeout(Duration::from_secs(5)),
            Ok(DraftFence::Retry)
        ));
        assert!(writer.finish(ExitMode::DiscardUnwritten));
        assert_eq!(open().try_draft("room", None).unwrap(), "saved draft");
    }

    #[test]
    fn expired_fence_keeps_the_queued_edits_debounce() {
        const WAIT: Duration = Duration::from_secs(5);
        let root = tempfile::tempdir().unwrap();
        let open =
            || LocalState::open_at(root.path(), "https://example.invalid", "viewer").unwrap();
        let writer = DraftWriter::start(open(), || {}).unwrap();
        let resume = writer.pause();
        let (observe, debounced) = mpsc::channel();
        assert!(writer.work.send(Work::ObserveDebounce(observe)).is_ok());
        assert!(writer.edit(
            Destination {
                room: "room".into(),
                root: None
            },
            draft("queued before the expired fence", 1),
        ));
        let expired = writer.request_fence_until(Instant::now()).unwrap();
        resume.send(()).unwrap();
        assert!(matches!(expired.recv_timeout(WAIT), Ok(DraftFence::Retry)));
        assert_eq!(debounced.recv_timeout(WAIT), Ok(true));
        assert_eq!(
            open().try_draft("room", None).unwrap(),
            "queued before the expired fence"
        );
    }

    #[test]
    fn fence_budget_is_checked_before_each_destination_and_each_write() {
        let root = tempfile::tempdir().unwrap();
        let mut store =
            LocalState::open_at(root.path(), "https://example.invalid", "viewer").unwrap();
        let channel = Destination {
            room: "room".into(),
            root: None,
        };
        let reply = Destination {
            root: Some("thread".into()),
            ..channel.clone()
        };
        let discard = WriterDiscard::default();
        let mut batch = Batch::default();
        batch.insert(channel.clone(), draft("channel", 1));
        batch.insert(reply.clone(), draft("reply", 2));
        let mut budget = true;
        assert_eq!(
            batch.flush_while(&mut store, &discard, WriteMode::Cancellable, || {
                std::mem::take(&mut budget)
            }),
            None
        );
        assert_eq!(batch.pending.len(), 1);
        for (key, text) in [(&channel, "channel"), (&reply, "reply")] {
            let expected = if batch.pending.contains_key(key) {
                ""
            } else {
                text
            };
            assert_eq!(
                store.try_draft(&key.room, key.root.as_deref()).unwrap(),
                expected
            );
        }
        assert!(batch.flush(&mut store, &discard, WriteMode::Cancellable));

        batch.insert(channel.clone(), draft("first edit", 3));
        batch.insert(channel.clone(), draft("last edit", 4));
        let mut budget = true;
        assert_eq!(
            batch.flush_while(&mut store, &discard, WriteMode::Cancellable, || {
                std::mem::take(&mut budget)
            }),
            None
        );
        assert_eq!(store.try_draft("room", None).unwrap(), "first edit");
        assert_eq!(batch.pending[&channel].0, "last edit");
        assert!(batch.flush(&mut store, &discard, WriteMode::Cancellable));
        assert_eq!(store.try_draft("room", None).unwrap(), "last edit");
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
                while !discarded.revoked() {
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
    fn debounce_retries_after_the_storage_lock_is_released_without_a_fence() {
        const WAIT: Duration = Duration::from_secs(5);
        let root = tempfile::tempdir().unwrap();
        let open =
            || LocalState::open_at(root.path(), "https://example.invalid", "viewer").unwrap();
        let writer = DraftWriter::start(open(), || {}).unwrap();
        let lock = std::fs::File::options()
            .read(true)
            .write(true)
            .open(root.path().join("drafts-v1/.updates.lock"))
            .unwrap();
        lock.lock().unwrap();
        let (observe, debounced) = mpsc::channel();
        assert!(writer.work.send(Work::ObserveDebounce(observe)).is_ok());
        assert!(writer.edit(
            Destination {
                room: "room".into(),
                root: None
            },
            draft("debounced edit", 1),
        ));
        assert_eq!(debounced.recv_timeout(WAIT), Ok(false));
        drop(lock);
        let deadline = Instant::now() + WAIT;
        while !debounced
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap()
        {}
        assert_eq!(open().try_draft("room", None).unwrap(), "debounced edit");
        assert!(writer.finish(ExitMode::Save));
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
