use super::Snapshot;
use crate::workspace::{Destination, Draft};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
};

/// The last frame accepted by the renderer and its final pending edits.
#[derive(Clone, Default)]
pub(crate) struct DraftDisplay(Arc<Mutex<Display>>);

#[derive(Default)]
struct Display {
    frame: Option<Arc<Frame>>,
    expired: bool,
    stopped: bool,
}

pub(super) struct Frame {
    epoch: u64,
    editors: [Option<(Destination, u64)>; 2],
    final_edits: OnceLock<HashMap<Destination, Draft>>,
}

impl Frame {
    fn new(snapshot: &Snapshot) -> Option<Self> {
        let editors = if let Some((key, draft)) = &snapshot.local_editor {
            [Some((key.clone(), draft.edit)), None]
        } else {
            [
                snapshot
                    .selection
                    .destination(false)
                    .map(|key| (key, snapshot.draft.edit)),
                snapshot
                    .selection
                    .destination(true)
                    .map(|key| (key, snapshot.reply_draft.edit)),
            ]
        };
        (snapshot.signed_in && editors.iter().any(Option::is_some)).then(|| Self {
            epoch: snapshot.epoch,
            editors,
            final_edits: OnceLock::new(),
        })
    }

    fn finish(&self, pending: &HashMap<Destination, Draft>) {
        self.final_edits.get_or_init(|| {
            self.editors
                .iter()
                .flatten()
                .filter_map(|(key, shown)| {
                    let draft = pending.get(key).filter(|draft| draft.edit > *shown)?;
                    Some((key.clone(), draft.clone()))
                })
                .collect()
        });
    }

    pub(super) fn editors(&self) -> impl Iterator<Item = &(Destination, u64)> {
        self.editors.iter().flatten()
    }

    pub(super) fn final_edits(&self) -> Option<&HashMap<Destination, Draft>> {
        self.final_edits.get()
    }
}

impl DraftDisplay {
    pub(super) fn shows(&self, epoch: u64, key: &Destination) -> bool {
        let display = self.0.lock().unwrap();
        !display.expired
            && !display.stopped
            && display.frame.as_ref().is_some_and(|frame| {
                frame.epoch == epoch && frame.editors().any(|(shown, _)| shown == key)
            })
    }

    /// Called while the UI still owns the pending edits for the outgoing frame.
    pub(crate) fn render(&self, next: &Snapshot, pending: &HashMap<Destination, Draft>) -> bool {
        let mut display = self.0.lock().unwrap();
        if display.stopped {
            return false;
        }
        if display.expired {
            if let Some(frame) = &display.frame {
                if next.epoch <= frame.epoch {
                    return false;
                }
                frame.finish(pending);
            }
            display.expired = false;
        }
        display.frame = Frame::new(next).map(Arc::new);
        true
    }

    pub(crate) fn stop(&self, pending: &HashMap<Destination, Draft>) {
        let mut display = self.0.lock().unwrap();
        display.stopped = true;
        if let Some(frame) = &display.frame {
            frame.finish(pending);
        }
    }

    pub(super) fn expire(&self, epoch: u64) -> Option<Arc<Frame>> {
        let mut display = self.0.lock().unwrap();
        let frame = display
            .frame
            .as_ref()
            .filter(|frame| frame.epoch == epoch)?
            .clone();
        display.expired = true;
        Some(frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::Selection;

    #[test]
    fn reconnect_reply_handoff_keeps_only_the_exact_pending_editor() {
        let target = Destination {
            room: "room".into(),
            root: Some("open-root".into()),
        };
        let channel = Destination {
            root: None,
            ..target.clone()
        };
        let shown = Draft {
            text: "shown".into(),
            edit: 3,
        };
        let last = Draft {
            text: "queued".into(),
            edit: 4,
        };
        let display = DraftDisplay::default();
        let pending = HashMap::from([
            (target.clone(), last.clone()),
            (channel.clone(), last.clone()),
        ]);
        assert!(display.render(
            &Snapshot {
                epoch: 5,
                signed_in: true,
                workspace_withheld: true,
                local_editor: Some((target.clone(), shown)),
                ..Snapshot::default()
            },
            &pending
        ));
        assert!(display.shows(5, &target));
        assert!(!display.shows(5, &channel));
        assert!(!display.shows(6, &target));
        let frame = display.expire(5).unwrap();
        assert!(display.render(
            &Snapshot {
                epoch: 6,
                ..Snapshot::default()
            },
            &pending
        ));
        assert_eq!(
            frame.final_edits().unwrap(),
            &HashMap::from([(target, last)])
        );
    }

    #[test]
    fn only_expiry_transfers_the_exact_open_reply_and_only_once() {
        let selection = Selection {
            room: Some("room".into()),
            root: Some("open-root".into()),
            ..Selection::default()
        };
        let channel = selection.destination(false).unwrap();
        let reply = selection.destination(true).unwrap();
        let other_reply = Destination {
            root: Some("other-root".into()),
            ..reply.clone()
        };
        let draft = |edit| Draft {
            text: format!("edit {edit}"),
            edit,
        };
        let before = Snapshot {
            epoch: 5,
            signed_in: true,
            selection,
            draft: draft(3),
            reply_draft: draft(4),
            ..Snapshot::default()
        };
        let after = Snapshot {
            epoch: 6,
            ..Snapshot::default()
        };
        let pending = HashMap::from([
            (channel, draft(3)),
            (reply.clone(), draft(5)),
            (other_reply, draft(6)),
        ]);
        for expired in [false, true] {
            let display = DraftDisplay::default();
            assert!(display.render(&before, &HashMap::new()));
            let original = Arc::clone(display.0.lock().unwrap().frame.as_ref().unwrap());
            if expired {
                assert!(Arc::ptr_eq(
                    &display.expire(before.epoch).unwrap(),
                    &original
                ));
            }
            assert!(display.render(&after, &pending));
            display.stop(&HashMap::from([(reply.clone(), draft(9))]));
            if expired {
                assert_eq!(
                    original.final_edits(),
                    Some(&HashMap::from([(reply.clone(), draft(5))]))
                );
            } else {
                assert!(original.final_edits().is_none());
            }
        }
    }
}
