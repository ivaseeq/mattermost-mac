use super::{Binding, Editor, Gesture, Rejection, Targets};
use crate::{Navigation, Postroom, Sender, Snapshot, Ui, controller::AttachmentScope};
use block2::RcBlock;
use i_slint_core::window::WindowInner;
use objc2::{MainThreadMarker, rc::Retained};
use objc2_app_kit::{
    NSAlert, NSAlertSecondButtonReturn, NSAlertThirdButtonReturn, NSApplication, NSModalResponse,
    NSModalResponseCancel, NSView, NSWindow,
};
use objc2_foundation::NSString;
use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::{
    ComponentHandle, Timer,
    winit_030::{WinitWindowAccessor, winit::event::WindowEvent},
};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    sync::atomic::Ordering,
    time::Duration,
};

type DropTargets = Targets<AttachmentScope>;

#[derive(Clone)]
pub(crate) struct FileDrop {
    ui: slint::Weak<Postroom>,
    active: Rc<RefCell<Option<Rc<Driver>>>>,
}

struct Driver {
    ui: slint::Weak<Postroom>,
    binding: Binding,
    gesture: RefCell<Gesture<DropTargets, { mm_client::MAX_POST_FILES }>>,
    serial: Cell<u64>,
    pending: RefCell<Option<Pending>>,
}

struct Pending {
    serial: u64,
    alert: Retained<NSAlert>,
    targets: DropTargets,
    paths: Vec<PathBuf>,
}

impl FileDrop {
    pub(crate) fn new(
        ui: &Postroom,
        state: &Ui,
        commands: &Sender,
        navigation: &Navigation,
    ) -> Self {
        let drop = Self {
            ui: ui.as_weak(),
            active: Rc::default(),
        };
        let weak = Rc::downgrade(&drop.active);
        ui.on_cancel_file_drop(move || {
            if let Some(active) = weak.upgrade() {
                let driver = active.borrow().clone();
                if let Some(driver) = driver {
                    driver.cancel();
                }
            }
        });
        drop.bind_foreground(state, commands, navigation, || true);
        drop
    }

    /// Bind one window visit. A managed owner must supply the dispatcher
    /// predicate for this exact activation, including when a worker is reused.
    pub(crate) fn bind_foreground(
        &self,
        state: &Ui,
        commands: &Sender,
        navigation: &Navigation,
        is_current: impl Fn() -> bool + 'static,
    ) {
        self.unbind();
        self.active.replace(Some(Rc::new(Driver {
            ui: self.ui.clone(),
            binding: Binding {
                state: state.clone(),
                commands: commands.clone(),
                navigation: navigation.clone(),
                is_current: Box::new(is_current),
            },
            gesture: RefCell::default(),
            serial: Cell::default(),
            pending: RefCell::default(),
        })));
    }

    /// Close the outgoing sheet and discard its file paths before clearing
    /// the workspace. Its timer and completion only hold weak references.
    pub(crate) fn unbind(&self) {
        let old = self.active.borrow_mut().take();
        if let Some(old) = old {
            old.cancel();
        }
    }

    pub(crate) fn event(&self, event: &WindowEvent) {
        let Some(driver) = self.active.borrow().clone() else {
            return;
        };
        match event {
            WindowEvent::HoveredFile(path) => {
                driver.gesture.borrow_mut().hover(path, || driver.capture());
            }
            WindowEvent::DroppedFile(path) => {
                if driver.gesture.borrow_mut().dropped(path) {
                    // Winit queues the full drop in AppKit's performDragOperation.
                    // Finish outside the window event filter, after the batch.
                    let weak = Rc::downgrade(&driver);
                    Timer::single_shot(Duration::ZERO, move || {
                        if let Some(driver) = weak.upgrade() {
                            driver.present();
                        }
                    });
                }
            }
            WindowEvent::HoveredFileCancelled => driver.gesture.borrow_mut().cancel(),
            WindowEvent::Occluded(true) | WindowEvent::CloseRequested | WindowEvent::Destroyed => {
                driver.cancel();
            }
            _ => {}
        }
    }
}

impl Driver {
    fn capture(&self) -> Option<DropTargets> {
        let ui = self.ui.upgrade()?;
        self.sheet_parent(&ui)?;
        let state = self.binding.state.lock().unwrap();
        let view = &state.view;
        if state.switching_account || !view.post_access_online {
            return None;
        }
        let intent = self.binding.navigation.load(Ordering::Acquire);
        let capture = |editor| {
            editor_visible(&ui, editor)
                .then(|| AttachmentScope::capture(view, intent, matches!(editor, Editor::Reply)))
                .flatten()
        };
        let targets = Targets {
            channel: capture(Editor::Channel),
            reply: capture(Editor::Reply),
        };
        (targets.channel.is_some() || targets.reply.is_some()).then_some(targets)
    }

    fn sheet_parent(&self, ui: &Postroom) -> Option<Retained<NSWindow>> {
        if !(self.binding.is_current)() || self.pending.borrow().is_some() || !unobstructed(ui) {
            return None;
        }
        let app = NSApplication::sharedApplication(MainThreadMarker::new()?);
        if app.modalWindow().is_some() {
            return None;
        }
        let window = ui.window().with_winit_window(|window| {
            let handle = window.window_handle().ok()?;
            let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
                return None;
            };
            // Winit owns the AppKit view for the duration of the handle borrow.
            unsafe { handle.ns_view.cast::<NSView>().as_ref().window() }
        })??;
        window.attachedSheet().is_none().then_some(window)
    }

    fn present(self: &Rc<Self>) {
        let result = self.gesture.borrow_mut().finish();
        let Some(ui) = self.ui.upgrade() else { return };
        let Some(parent) = self.sheet_parent(&ui) else {
            return;
        };
        let (mut targets, paths) = match result {
            Ok(Some(batch)) => batch,
            Ok(None) => return,
            Err(reason) => {
                ui.set_file_chooser_feedback(match reason {
                    Rejection::Limit => ui.get_drop_limit_notice(),
                    Rejection::Invalid => ui.get_drop_invalid_notice(),
                });
                return;
            }
        };
        let state = self.binding.state.lock().unwrap();
        if state.switching_account {
            return;
        }
        let view = &state.view;
        targets.channel = targets
            .channel
            .filter(|scope| self.current(&ui, view, Editor::Channel, scope));
        targets.reply = targets
            .reply
            .filter(|scope| self.current(&ui, view, Editor::Reply, scope));
        let channel = targets.get(Editor::Channel).is_some();
        let reply = targets.get(Editor::Reply).is_some();
        if !channel && !reply {
            return;
        }
        let room = if view.channel.is_empty() {
            ui.get_selected_room()
        } else {
            view.channel.as_str().into()
        };
        let mut context = ui.invoke_drop_channel_context(room).to_string();
        if reply {
            let root = ui.get_thread_root();
            let summary = view
                .thread_parent
                .iter()
                .chain(view.posts.iter())
                .find(|post| post.id == root.as_str())
                .map(|post| {
                    let body = post.body.lines().next().unwrap_or("");
                    let summary: String = body.chars().take(96).collect();
                    format!("{} — {}", post.author, summary)
                });
            context.push('\n');
            context.push_str(&ui.invoke_drop_reply_context(summary.map_or(root, Into::into)));
        }
        drop(state);

        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str(
            &ui.invoke_drop_title(paths.len() as i32),
        ));
        alert.setInformativeText(&NSString::from_str(&context));
        let cancel = alert.addButtonWithTitle(&NSString::from_str(&ui.get_drop_cancel_label()));
        // A default Return must never attach files. Escape always cancels.
        cancel.setKeyEquivalent(&NSString::from_str("\u{1b}"));
        if channel {
            let _ = alert.addButtonWithTitle(&NSString::from_str(&ui.get_drop_channel_label()));
        }
        if reply {
            let _ = alert.addButtonWithTitle(&NSString::from_str(&ui.get_drop_reply_label()));
        }

        let serial = self.serial.get().wrapping_add(1);
        self.serial.set(serial);
        self.pending.replace(Some(Pending {
            serial,
            alert: alert.clone(),
            targets,
            paths,
        }));
        let weak = Rc::downgrade(self);
        let reply_response = if channel {
            NSAlertThirdButtonReturn
        } else {
            NSAlertSecondButtonReturn
        };
        let completion = RcBlock::new(move |response: NSModalResponse| {
            let editor = if response == NSAlertSecondButtonReturn && channel {
                Some(Editor::Channel)
            } else if reply && response == reply_response {
                Some(Editor::Reply)
            } else {
                None
            };
            if let Some(driver) = weak.upgrade() {
                driver.complete(serial, editor);
            }
        });
        alert.beginSheetModalForWindow_completionHandler(&parent, Some(&completion));
    }

    fn current(
        &self,
        ui: &Postroom,
        view: &Snapshot,
        editor: Editor,
        scope: &AttachmentScope,
    ) -> bool {
        view.post_access_online
            && editor_visible(ui, editor)
            && scope.matches(view, self.binding.navigation.load(Ordering::Acquire))
    }

    fn complete(&self, serial: u64, editor: Option<Editor>) {
        let mut active = self.pending.borrow_mut();
        if active
            .as_ref()
            .is_none_or(|pending| pending.serial != serial)
        {
            return;
        }
        let pending = active.take().unwrap();
        drop(active);
        let (Some(editor), Some(ui)) = (editor, self.ui.upgrade()) else {
            return;
        };
        self.binding.confirm(
            pending.targets,
            pending.paths,
            editor,
            unobstructed(&ui) && editor_visible(&ui, editor),
        );
    }

    fn cancel(&self) {
        self.gesture.borrow_mut().cancel();
        let pending = self.pending.borrow_mut().take();
        if let Some(pending) = pending {
            let sheet = pending.alert.window();
            if let Some(parent) = sheet.sheetParent() {
                parent.endSheet_returnCode(&sheet, NSModalResponseCancel);
            }
        }
    }
}

fn editor_visible(ui: &Postroom, editor: Editor) -> bool {
    match editor {
        Editor::Channel => ui.get_drop_channel_visible(),
        Editor::Reply => ui.get_drop_reply_visible(),
    }
}

fn unobstructed(ui: &Postroom) -> bool {
    ui.window().is_visible()
        && !ui.window().is_minimized()
        && WindowInner::from_pub(ui.window())
            .active_popups()
            .is_empty()
}
