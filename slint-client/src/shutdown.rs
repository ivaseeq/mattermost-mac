//! A single drain for normal event-loop return and native application quit.
use super::{Command, Postroom, Sender, Ui};
use crate::draft_io::ExitMode;
use slint::{CloseRequestResponse, ComponentHandle};
use std::{
    cell::Cell,
    sync::{Arc, OnceLock},
};
use tokio::task::JoinError;

#[cfg(target_os = "macos")]
mod macos;

#[derive(Clone, Default)]
pub(super) struct ExitCheck {
    approved: Arc<OnceLock<ExitMode>>,
}

impl ExitCheck {
    pub fn wire(
        ui: &Postroom,
        state: Ui,
        commands: Sender,
        runtime: tokio::runtime::Handle,
    ) -> Self {
        let guard = Self::default();
        let weak = ui.as_weak();
        ui.window().on_close_requested(move || {
            if let Some(ui) = weak.upgrade() {
                ui.invoke_request_quit();
            }
            CloseRequestResponse::KeepWindowShown
        });
        let approval = guard.clone();
        let weak = ui.as_weak();
        ui.on_request_quit(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_checking_drafts() || ui.get_exit_warning_open() {
                return;
            }
            let request = stamp(&state);
            let (response, result) = tokio::sync::oneshot::channel();
            ui.set_checking_drafts(true);
            let _ = commands.send(Command::CheckDrafts(response));
            let (weak, state, approval) = (weak.clone(), state.clone(), approval.clone());
            runtime.spawn(async move {
                let saved = result.await.unwrap_or(false);
                let _ = weak.upgrade_in_event_loop(move |window| {
                    window.set_checking_drafts(false);
                    // A late success never authorizes closing a newer editor.
                    if stamp(&state) != request {
                        return;
                    }
                    if saved {
                        approval.quit(ExitMode::Save);
                    } else {
                        window.invoke_warn_before_quit();
                    }
                });
            });
        });
        let approval = guard.clone();
        ui.on_abandon_unsaved_edits(move || approval.quit(ExitMode::DiscardUnwritten));
        guard
    }

    fn quit(&self, mode: ExitMode) {
        if slint::quit_event_loop().is_ok() {
            let _ = self.approved.set(mode);
        }
    }

    // A system quit can bypass Window::on_close_requested. At this point
    // the native loop may never resume, so wait for the worker directly.
    pub fn before_stop(&self, ui: &Postroom, commands: &Sender) -> ExitMode {
        if let Some(mode) = self.approved.get() {
            return *mode;
        }
        loop {
            let (response, result) = tokio::sync::oneshot::channel();
            if commands.send(Command::CheckDrafts(response)).is_err() {
                break;
            }
            if result.blocking_recv().unwrap_or(false) {
                break;
            }
            #[cfg(target_os = "macos")]
            {
                if macos::retry(ui) {
                    continue;
                }
                return ExitMode::DiscardUnwritten;
            }
            #[cfg(not(target_os = "macos"))]
            {
                eprintln!("{}", ui.get_exit_failure());
                break;
            }
        }
        ExitMode::Save
    }
}

fn stamp(state: &Ui) -> (u64, u64) {
    let state = state.lock().unwrap();
    (state.view.epoch, state.edit)
}

type Finish = Box<dyn FnOnce(&Postroom) -> Result<(), JoinError>>;

#[derive(Default)]
pub(super) struct Shutdown {
    finish: Cell<Option<Finish>>,
    error: Cell<Option<JoinError>>,
    #[cfg(target_os = "macos")]
    menu: std::cell::OnceCell<macos::QuitMenu>,
}

impl Shutdown {
    #[cfg(target_os = "macos")]
    pub fn connect_quit_menu(&self, window: &slint::Weak<Postroom>) {
        if self.menu.get().is_none()
            && let Some(menu) = macos::QuitMenu::install(window.clone())
        {
            let _ = self.menu.set(menu);
        }
    }

    pub(super) fn install(
        &self,
        finish: impl FnOnce(&Postroom) -> Result<(), JoinError> + 'static,
    ) {
        self.finish.set(Some(Box::new(finish)));
    }

    pub(super) fn finish(&self, window: &Postroom) {
        // Take before invoking. Closing a surface can dispatch more events.
        if let Some(finish) = self.finish.take() {
            self.error.set(finish(window).err());
        }
    }

    pub(super) fn result(&self) -> Result<(), JoinError> {
        self.error.take().map_or(Ok(()), Err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    #[test]
    fn native_quit_and_normal_return_drain_the_same_work_once() {
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        let stop = Rc::new(Shutdown::default());
        let count = Rc::new(Cell::new(0));
        let calls = count.clone();
        let nested = stop.clone();
        stop.install(move |window| {
            calls.set(calls.get() + 1);
            nested.finish(window);
            Ok(())
        });
        stop.finish(&ui);
        stop.finish(&ui);
        stop.result().unwrap();
        assert_eq!(count.get(), 1);
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for the quit warning controls"]
    fn failed_draft_quit_keeps_the_editor_and_requires_an_explicit_choice() {
        use i_slint_backend_testing::ElementHandle;
        use slint::platform::Key;
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.window().set_size(slint::PhysicalSize::new(640, 500));
        ui.show().unwrap();
        ui.window()
            .dispatch_event(slint::platform::WindowEvent::WindowActiveChanged(true));
        ui.set_signed_in(true);
        ui.set_draft("pending text".into());
        let settle = || {
            for _ in 0..3 {
                i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(25));
            }
        };
        settle();
        let discarded = Rc::new(Cell::new(0));
        let clicks = discarded.clone();
        ui.on_abandon_unsaved_edits(move || clicks.set(clicks.get() + 1));
        let retries = Rc::new(Cell::new(0));
        let checks = retries.clone();
        ui.on_request_quit(move || checks.set(checks.get() + 1));
        for (language, stay) in [("en", "Keep editing"), ("ru", "Продолжить редактирование")]
        {
            slint::select_bundled_translation(language).unwrap();
            ui.invoke_warn_before_quit();
            settle();
            assert!(ui.get_exit_warning_open());
            assert!(!ui.get_channel_readable());
            let first = ElementHandle::find_by_accessible_label(&ui, stay)
                .next()
                .unwrap();
            assert!(first.size().height > 0.);
            let key = |key: Key| {
                use slint::platform::WindowEvent;
                ui.window()
                    .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
                ui.window()
                    .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
                settle();
            };
            key(Key::Return);
            assert!(!ui.get_exit_warning_open());
            assert_eq!(ui.get_draft(), "pending text");
            let before = retries.get();
            ui.invoke_warn_before_quit();
            settle();
            key(Key::Tab);
            key(Key::Return);
            assert_eq!(retries.get(), before + 1);
            assert!(!ui.get_exit_warning_open());
            ui.invoke_warn_before_quit();
            settle();
            key(Key::Tab);
            key(Key::Tab);
            key(Key::Escape);
            assert!(!ui.get_exit_warning_open());
            assert_eq!(discarded.get(), 0);
            assert_eq!(ui.get_draft(), "pending text");
        }
        ui.invoke_warn_before_quit();
        let button = ElementHandle::find_by_accessible_label(&ui, &ui.get_exit_anyway())
            .next()
            .unwrap();
        button.invoke_accessible_default_action();
        assert_eq!(discarded.get(), 1);
        ui.hide().unwrap();
    }
}
