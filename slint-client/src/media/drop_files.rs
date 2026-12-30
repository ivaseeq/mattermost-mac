use crate::{Command, Navigation, Sender, Ui, controller::AttachmentScope};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(crate) use macos::FileDrop;

#[derive(Clone, Copy)]
enum Editor {
    Channel,
    Reply,
}

struct Targets<T> {
    channel: Option<T>,
    reply: Option<T>,
}

impl<T> Targets<T> {
    fn get(&self, editor: Editor) -> Option<&T> {
        match editor {
            Editor::Channel => self.channel.as_ref(),
            Editor::Reply => self.reply.as_ref(),
        }
    }

    fn confirm(self, editor: Editor, current: impl FnOnce(&T) -> bool) -> Option<T> {
        match editor {
            Editor::Channel => self.channel,
            Editor::Reply => self.reply,
        }
        .filter(current)
    }
}

struct Binding {
    state: Ui,
    commands: Sender,
    navigation: Navigation,
    is_current: Box<dyn Fn() -> bool>,
}

impl Binding {
    fn confirm(
        &self,
        targets: Targets<AttachmentScope>,
        paths: Vec<PathBuf>,
        editor: Editor,
        visible: bool,
    ) {
        if !visible || !(self.is_current)() {
            return;
        }
        let state = self.state.lock().unwrap();
        if state.switching_account || !state.view.post_access_online {
            return;
        }
        let intent = self.navigation.load(Ordering::Acquire);
        if let Some(scope) = targets.confirm(editor, |scope| scope.matches(&state.view, intent)) {
            let _ = self.commands.send(Command::PickAttachments(
                scope,
                // Use the bounded external-input upload path, as for pasted files.
                super::AttachmentSelection::Files {
                    paths,
                    pasted: true,
                },
            ));
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
enum Rejection {
    Limit,
    Invalid,
}

// Winit 0.30 on macOS sends the filename list at entry and again on release,
// one event per file, without a group ID, end marker or release coordinates.
// The two lists must agree before asking the user to choose a destination.
struct Gesture<T, const LIMIT: usize> {
    batch: Option<Batch<T>>,
}

struct Batch<T> {
    targets: Option<T>,
    paths: Vec<PathBuf>,
    rejected: Option<Rejection>,
    dropping: bool,
    matched: usize,
}

impl<T, const LIMIT: usize> Default for Gesture<T, LIMIT> {
    fn default() -> Self {
        Self { batch: None }
    }
}

impl<T, const LIMIT: usize> Gesture<T, LIMIT> {
    fn hover(&mut self, path: &Path, targets: impl FnOnce() -> Option<T>) {
        if self.batch.as_ref().is_none_or(|batch| batch.dropping) {
            self.batch = Some(Batch {
                targets: targets(),
                paths: Vec::new(),
                rejected: None,
                dropping: false,
                matched: 0,
            });
        }
        let batch = self.batch.as_mut().unwrap();
        if batch.targets.is_none() || batch.rejected.is_some() {
            return;
        }
        batch.rejected = if batch.paths.len() == LIMIT {
            Some(Rejection::Limit)
        } else if !path.is_absolute() || path.file_name().is_none() {
            Some(Rejection::Invalid)
        } else {
            batch.paths.push(path.to_owned());
            None
        };
    }

    // True schedules one flush after the events from this native drop. Any
    // mismatch, including a suffix beyond the announced count, poisons it.
    fn dropped(&mut self, path: &Path) -> bool {
        let Some(batch) = self.batch.as_mut() else {
            return false;
        };
        let first = !std::mem::replace(&mut batch.dropping, true);
        if batch.rejected.is_none() && batch.targets.is_some() {
            if batch.paths.get(batch.matched).is_some_and(|p| p == path) {
                batch.matched += 1;
            } else {
                batch.rejected = Some(Rejection::Invalid);
            }
        }
        first
    }

    fn finish(&mut self) -> Result<Option<(T, Vec<PathBuf>)>, Rejection> {
        if self.batch.as_ref().is_none_or(|batch| !batch.dropping) {
            return Ok(None);
        }
        let batch = self.batch.take().unwrap();
        let Some(targets) = batch.targets else {
            return Ok(None);
        };
        if let Some(error) = batch.rejected {
            return Err(error);
        }
        if batch.matched != batch.paths.len() {
            return Err(Rejection::Invalid);
        }
        Ok(Some((targets, batch.paths)))
    }

    fn cancel(&mut self) {
        self.batch = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> PathBuf {
        std::env::temp_dir().join("postroom-drop-test").join(name)
    }

    #[test]
    fn only_the_complete_ordered_drop_produces_a_batch() {
        let mut drop = Gesture::<_, 5>::default();
        let [a, b] = [fixture("Файл.txt"), fixture("Image.png")];
        let (a, b) = (a.as_path(), b.as_path());
        drop.hover(a, || Some("original"));
        drop.hover(b, || panic!("keep the original scope"));
        assert!(drop.finish().unwrap().is_none());
        assert!(drop.dropped(a));
        assert!(!drop.dropped(b));
        assert_eq!(
            drop.finish().unwrap(),
            Some(("original", vec![a.into(), b.into()])),
        );
        assert!(!drop.dropped(b));
        assert!(drop.finish().unwrap().is_none());
    }

    #[test]
    fn denies_over_limit_suffix_and_missing_events_as_whole_gestures() {
        let mut drop = Gesture::<_, 2>::default();
        let [a, b, c] = [fixture("a"), fixture("b"), fixture("c")];
        let (a, b, c) = (a.as_path(), b.as_path(), c.as_path());
        for path in [a, b, c] {
            drop.hover(path, || Some(()));
        }
        assert!(drop.dropped(a));
        assert!(!drop.dropped(b));
        assert!(!drop.dropped(c));
        assert!(matches!(drop.finish(), Err(Rejection::Limit)));

        for events in [&[a, b, c][..], &[a][..], &[b, a][..]] {
            drop.hover(a, || Some(()));
            drop.hover(b, || Some(()));
            for path in events {
                drop.dropped(path);
            }
            assert!(matches!(drop.finish(), Err(Rejection::Invalid)));
        }
    }

    #[test]
    fn ignores_hover_cancel_and_missing_targets_and_rejects_urls() {
        let mut drop = Gesture::<_, 5>::default();
        let file = fixture("a");
        let file = file.as_path();
        drop.hover(file, || Some(()));
        drop.cancel();
        assert!(!drop.dropped(file));
        drop.hover(file, || Some(()));
        assert!(drop.dropped(file));
        drop.cancel();
        assert!(drop.finish().unwrap().is_none());
        drop.hover(file, || None);
        drop.hover(file, || panic!("no retargeting a blocked gesture"));
        drop.dropped(file);
        assert!(drop.finish().unwrap().is_none());
        let url = Path::new("file:///fixture/a");
        drop.hover(url, || Some(()));
        drop.dropped(url);
        assert!(matches!(drop.finish(), Err(Rejection::Invalid)));
    }

    #[test]
    fn confirmation_never_falls_back_from_a_hidden_or_stale_editor() {
        let compact = Targets {
            channel: None,
            reply: Some("parent-a"),
        };
        assert_eq!(compact.confirm(Editor::Channel, |_| panic!("hidden")), None);
        let docked = || Targets {
            channel: Some("room-a"),
            reply: Some("parent-a"),
        };
        assert_eq!(docked().get(Editor::Reply), Some(&"parent-a"));
        assert_eq!(
            docked().confirm(Editor::Reply, |scope| *scope == "parent-b"),
            None
        );
        assert_eq!(
            docked().confirm(Editor::Channel, |scope| *scope == "room-a"),
            Some("room-a"),
        );
    }

    #[test]
    fn held_drop_cannot_cross_account_visits_and_a_fresh_drop_uses_b() {
        use crate::{Snapshot, workspace::Selection};
        use std::{cell::Cell, rc::Rc, sync::Arc};
        use tokio::sync::mpsc;

        let current = Rc::new(Cell::new(1));
        let bind = |visit, server: &str| {
            let state = Ui::default();
            state.lock().unwrap().view = Arc::new(Snapshot {
                signed_in: true,
                post_access_online: true,
                server: server.into(),
                selection: Selection {
                    team: "same-team".into(),
                    room: Some("same-room".into()),
                    root: Some("same-thread".into()),
                    ..Default::default()
                },
                ..Default::default()
            });
            let (commands, received) = mpsc::unbounded_channel();
            let current = current.clone();
            (
                Binding {
                    state,
                    commands,
                    navigation: Navigation::default(),
                    is_current: Box::new(move || current.get() == visit),
                },
                received,
            )
        };
        let file = fixture("same-file.txt");
        let normalize = |binding: &Binding| {
            let mut drop = Gesture::<_, 5>::default();
            drop.hover(&file, || {
                let state = binding.state.lock().unwrap();
                Some(Targets {
                    channel: None,
                    reply: AttachmentScope::capture(&state.view, 0, true),
                })
            });
            assert!(drop.dropped(&file));
            drop.finish().unwrap().unwrap()
        };

        let (a, mut received_a) = bind(1, "https://a.example.test");
        let (held_targets, held_paths) = normalize(&a);
        current.set(2);
        let (b, mut received_b) = bind(2, "https://b.example.test");
        let (targets, paths) = normalize(&b);
        b.confirm(targets, paths, Editor::Reply, true);
        let Command::PickAttachments(
            scope,
            super::super::AttachmentSelection::Files { paths, pasted },
        ) = received_b.try_recv().unwrap()
        else {
            panic!("expected exactly one file selection in B");
        };
        assert!(pasted);
        assert_eq!(paths, [file]);
        assert!(scope.matches(&b.state.lock().unwrap().view, 0));
        assert!(!scope.matches(&a.state.lock().unwrap().view, 0));

        // A's original scope still matches its snapshot. The activation fence,
        // rather than matching room and thread IDs, rejects the late callback.
        current.set(3);
        let (_next_a, mut received_next_a) = bind(3, "https://a.example.test");
        a.confirm(held_targets, held_paths, Editor::Reply, true);
        assert!(received_a.try_recv().is_err());
        assert!(received_b.try_recv().is_err());
        assert!(received_next_a.try_recv().is_err());
    }
}

#[cfg(test)]
#[test]
#[ignore = "requires the Slint testing backend"]
fn drop_targets_follow_visible_editors_and_modal_state() {
    use crate::{Drafts, Postroom};
    use i_slint_backend_testing::mock_elapsed_time;
    use slint::{ComponentHandle, PhysicalSize};
    use std::time::Duration;

    i_slint_backend_testing::init_no_event_loop();
    let ui = Postroom::new().unwrap();
    ui.window().set_size(PhysicalSize::new(1180, 700));
    ui.show().unwrap();
    ui.set_signed_in(true);
    ui.set_selected_room("room".into());
    mock_elapsed_time(Duration::from_millis(32));
    assert!(ui.get_drop_channel_visible());
    assert!(!ui.get_drop_reply_visible());

    ui.set_thread_root("parent".into());
    assert!(ui.get_drop_channel_visible());
    assert!(ui.get_drop_reply_visible());

    ui.window().set_size(PhysicalSize::new(680, 640));
    mock_elapsed_time(Duration::from_millis(32));
    assert!(!ui.get_drop_channel_visible());
    assert!(ui.get_drop_reply_visible());
    ui.global::<Drafts>().set_visible(true);
    assert!(!ui.get_drop_channel_visible());
    assert!(!ui.get_drop_reply_visible());
    ui.global::<Drafts>().set_visible(false);
    ui.set_thread_root("".into());
    assert!(ui.get_drop_channel_visible());
    assert!(!ui.get_drop_reply_visible());
}
