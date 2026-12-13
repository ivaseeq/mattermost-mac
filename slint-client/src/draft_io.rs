use crate::workspace::Destination;
use local_state::LocalState;
use std::{
    collections::HashMap,
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const WRITE_DELAY: Duration = Duration::from_millis(160);

enum Work {
    Edit(Destination, String),
    Emoji(Vec<&'static str>),
    Remember(Destination),
    #[cfg(test)]
    Pause(Receiver<()>),
    Flush,
    Fence(Sender<bool>),
    Stop(Sender<bool>),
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
}

impl Drop for DraftWriter {
    fn drop(&mut self) {
        let (complete, result) = mpsc::channel();
        if self.work.send(Work::Stop(complete)).is_ok() {
            let _ = result.recv();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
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
            Ok(Work::Stop(ready)) => {
                let _ = ready.send(batch.flush(store));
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
