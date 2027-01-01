//! A single drain for normal event-loop return and native application quit.
use super::{Command, Postroom, Sender, Ui};
use crate::{
    account_dispatch::{self, StopOutcome},
    account_runtime::Activation,
    controller::runtime::ForegroundPorts,
    draft_io::ExitMode,
};
use slint::{CloseRequestResponse, ComponentHandle};
use std::{
    cell::Cell,
    rc::Rc,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::task::JoinError;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(super) use macos::{bind_dock_quit, initialize_application};

#[derive(Clone, Default)]
pub(super) struct ExitCheck {
    approved: Arc<OnceLock<ExitMode>>,
}

type ManagedOwner = (Ui, Activation, ForegroundPorts);

#[derive(Clone)]
struct ManagedExit {
    owner: Option<ManagedOwner>,
    dispatch: account_dispatch::Handle,
    scope: account_dispatch::ExitScope,
    stopped: Rc<Cell<bool>>,
}

impl ManagedExit {
    fn is_current(&self) -> bool {
        let activation = self.owner.as_ref().map(|(_, activation, _)| activation);
        self.dispatch.exit_scope(activation) == Some(self.scope)
    }

    fn forward_edits(&self) -> bool {
        let Some((state, activation, _)) = &self.owner else {
            return true;
        };
        let current = state.lock().unwrap();
        current.pending.iter().all(|(destination, draft)| {
            self.dispatch.foreground(
                activation,
                Command::Edit(current.view.epoch, destination.clone(), draft.clone()),
            )
        })
    }

    async fn save_and_stop(&self, mode: ExitMode) -> StopOutcome {
        let outcome = self.dispatch.stop_scoped_outcome(self.scope, mode).await;
        if outcome == StopOutcome::Stopped {
            self.stopped.set(true);
        }
        outcome
    }

    fn finish(&self, runtime: &tokio::runtime::Handle) -> Result<(), DrainError> {
        if self.stopped.get() {
            return Ok(());
        }
        if let Some((state, _, ports)) = &self.owner {
            let mut state = state.lock().unwrap();
            state.switching_account = true;
            state.draft_display.stop(&state.pending);
            drop(state);
            *ports.visibility.lock().unwrap() = None;
            ports.posting_visibility.clear();
        }
        self.dispatch.cancel_switch();
        // A system quit drains all owners even when their foreground event has
        // not reached the UI. Re-send UI edits only to their original visit.
        let edits_safe = !self.is_current() || self.forward_edits() || !self.is_current();
        let stopped = runtime.block_on(self.dispatch.stop(ExitMode::Save));
        if edits_safe && stopped {
            self.stopped.set(true);
            Ok(())
        } else {
            Err(DrainError::Unconfirmed)
        }
    }
}

/// A warning belongs to one route revision, even when both routes are vacant.
struct DiscardApproval<T>(Cell<Option<T>>);

impl<T: Copy + Eq> DiscardApproval<T> {
    fn warn(&self, requested: T, current: Option<T>) -> bool {
        if current != Some(requested) {
            return false;
        }
        self.0.set(Some(requested));
        true
    }

    fn take(&self, current: Option<T>) -> bool {
        self.0
            .take()
            .is_some_and(|approved| Some(approved) == current)
    }
}

/// Bind both the interactive and system-termination paths to the same route.
pub(super) fn wire_managed_exit(
    shutdown: &Shutdown,
    ui: &Postroom,
    active: Option<(&Ui, &Activation, &ForegroundPorts)>,
    dispatch: &account_dispatch::Handle,
    runtime: &tokio::runtime::Handle,
) {
    let owner =
        active.map(|(state, activation, ports)| (state.clone(), activation.clone(), ports.clone()));
    let activation = owner.as_ref().map(|(_, activation, _)| activation);
    let Some(scope) = dispatch.exit_scope(activation) else {
        return;
    };
    let route = ManagedExit {
        owner,
        scope,
        dispatch: dispatch.clone(),
        stopped: shutdown.managed_stopped.clone(),
    };
    shutdown.managed.set(Some((route.clone(), runtime.clone())));
    shutdown.legacy_disarmed.store(true, Ordering::Release);
    ui.set_checking_drafts(false);

    let deferred_save = shutdown.deferred_save.clone();
    let warning = Rc::new(DiscardApproval(Cell::new(None)));
    let window = ui.as_weak();
    let approval = warning.clone();
    let request = Rc::new(move |mode| {
        let Some(ui) = window.upgrade() else { return };
        if ui.get_checking_drafts() || ui.get_exit_warning_open() {
            return;
        }
        if !route.is_current() {
            if mode == ExitMode::Save && route.owner.is_some() {
                // Retry only on the exact vacant route that receives the old frame.
                deferred_save.set(route.dispatch.exit_scope(None));
            }
            return;
        }
        if route
            .owner
            .as_ref()
            .is_some_and(|(state, _, _)| state.lock().unwrap().switching_account)
        {
            return;
        }
        if mode == ExitMode::Save && !route.forward_edits() {
            if approval.warn(scope, route.is_current().then_some(scope)) {
                ui.invoke_warn_before_quit();
            }
            return;
        }
        if let Some((state, _, ports)) = &route.owner {
            state.lock().unwrap().switching_account = true;
            *ports.visibility.lock().unwrap() = None;
            ports.posting_visibility.clear();
        }

        let was_busy = ui.get_busy();
        ui.set_checking_drafts(true);
        ui.set_busy(true);
        let (weak, pending, pending_approval) = (ui.as_weak(), route.clone(), approval.clone());
        if slint::spawn_local(async move {
            let outcome = pending.save_and_stop(mode).await;
            let Some(window) = weak.upgrade() else { return };
            if outcome == StopOutcome::Stopped {
                window.set_checking_drafts(false);
                let _ = slint::quit_event_loop();
            } else if pending.is_current() {
                let catalog_error = outcome == StopOutcome::CatalogUnavailable;
                if catalog_error {
                    pending_approval.0.set(None);
                } else {
                    pending_approval.warn(scope, Some(scope));
                }
                reject_managed_exit(
                    &window,
                    pending.owner.as_ref().map(|(state, _, _)| state),
                    was_busy,
                    catalog_error,
                );
            }
        })
        .is_err()
            && approval.warn(scope, route.is_current().then_some(scope))
        {
            reject_managed_exit(
                &ui,
                route.owner.as_ref().map(|(state, _, _)| state),
                was_busy,
                false,
            );
        }
    });
    let save = request.clone();
    ui.on_request_quit(move || save(ExitMode::Save));
    ui.on_abandon_unsaved_edits(move || {
        // A newly installed handler has no approval from an older dialog.
        if warning.take(Some(scope)) {
            request(ExitMode::DiscardUnwritten);
        }
    });
    if shutdown.deferred_save.take() == Some(scope) && active.is_none() {
        ui.invoke_request_quit();
    }
}

fn reject_managed_exit(ui: &Postroom, state: Option<&Ui>, was_busy: bool, catalog_error: bool) {
    let busy = state.map_or(was_busy, |state| {
        let mut state = state.lock().unwrap();
        state.switching_account = false;
        state.view.busy
    });
    ui.set_checking_drafts(false);
    ui.set_busy(busy);
    if !ui.get_exit_warning_open() {
        if catalog_error {
            ui.invoke_warn_before_catalog_retry();
        } else {
            ui.invoke_warn_before_quit();
        }
    }
}

impl ExitCheck {
    pub fn wire(
        shutdown: &Shutdown,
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
        let legacy_disarmed = shutdown.legacy_disarmed.clone();
        ui.on_request_quit(move || {
            let Some(ui) = weak.upgrade() else { return };
            if legacy_disarmed.load(Ordering::Acquire)
                || ui.get_checking_drafts()
                || ui.get_exit_warning_open()
            {
                return;
            }
            if state.lock().unwrap().switching_account {
                // The runtime owns the transfer. Finish will join it before
                // deciding which controller to drain.
                let _ = slint::quit_event_loop();
                return;
            }
            let request = stamp(&state);
            let (response, result) = tokio::sync::oneshot::channel();
            ui.set_checking_drafts(true);
            let _ = commands.send(Command::CheckDrafts(response));
            let (weak, state, approval) = (weak.clone(), state.clone(), approval.clone());
            let legacy_disarmed = legacy_disarmed.clone();
            runtime.spawn(async move {
                let saved = result.await.unwrap_or(false);
                let _ = weak.upgrade_in_event_loop(move |window| {
                    if legacy_disarmed.load(Ordering::Acquire) {
                        return;
                    }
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
        let legacy_disarmed = shutdown.legacy_disarmed.clone();
        ui.on_abandon_unsaved_edits(move || {
            if !legacy_disarmed.load(Ordering::Acquire) {
                approval.quit(ExitMode::DiscardUnwritten);
            }
        });
        guard
    }

    fn quit(&self, mode: ExitMode) {
        if slint::quit_event_loop().is_ok() {
            let _ = self.approved.set(mode);
        }
    }

    // A system quit can bypass Window::on_close_requested. At this point
    // the final editor frame has been handed off, so check it directly.
    pub fn before_stop(&self, ui: &Postroom, commands: &Sender) -> Result<ExitMode, DrainError> {
        if self.approved.get() == Some(&ExitMode::DiscardUnwritten) {
            return Ok(ExitMode::DiscardUnwritten);
        }
        loop {
            let (response, result) = tokio::sync::oneshot::channel();
            commands
                .send(Command::CheckDrafts(response))
                .map_err(|_| DrainError::Unconfirmed)?;
            if result
                .blocking_recv()
                .map_err(|_| DrainError::Unconfirmed)?
            {
                return Ok(ExitMode::Save);
            }
            #[cfg(target_os = "macos")]
            {
                if macos::retry(ui) {
                    continue;
                }
                return Ok(ExitMode::DiscardUnwritten);
            }
            #[cfg(not(target_os = "macos"))]
            {
                return Err(DrainError::Unconfirmed);
            }
        }
    }
}

fn stamp(state: &Ui) -> (u64, u64) {
    let state = state.lock().unwrap();
    (state.view.epoch, state.edit)
}

#[derive(Debug)]
pub(super) enum DrainError {
    Unconfirmed,
    Join(JoinError),
}

impl std::fmt::Display for DrainError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unconfirmed => {
                formatter.write_str("Couldn’t confirm that drafts were saved before exit.")
            }
            Self::Join(error) => std::fmt::Display::fmt(error, formatter),
        }
    }
}

impl std::error::Error for DrainError {}

type Finish = Box<dyn FnOnce(&Postroom, bool) -> Result<(), DrainError>>;
type PrepareFinish = Box<dyn Fn() -> Result<(), DrainError>>;

#[derive(Default)]
pub(super) struct Shutdown {
    finish: Cell<Option<Finish>>,
    prepare_finish: Cell<Option<PrepareFinish>>,
    error: Cell<Option<DrainError>>,
    managed: Cell<Option<(ManagedExit, tokio::runtime::Handle)>>,
    managed_stopped: Rc<Cell<bool>>,
    deferred_save: Rc<Cell<Option<account_dispatch::ExitScope>>>,
    legacy_disarmed: Arc<AtomicBool>,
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
        finish: impl FnOnce(&Postroom, bool) -> Result<(), DrainError> + 'static,
    ) {
        self.finish.set(Some(Box::new(finish)));
    }

    pub(super) fn prepare_finish(&self, prepare: impl Fn() -> Result<(), DrainError> + 'static) {
        self.prepare_finish.set(Some(Box::new(prepare)));
    }

    pub(super) fn finish(&self, window: &Postroom) {
        self.finish_attempt(window);
    }

    pub(super) fn finish_after_event_loop(&self, window: &Postroom) {
        // The native window may never have delivered Destroyed. Give a retained
        // owner one more save attempt before its runtime goes away.
        if !self.finish_attempt(window) {
            self.finish_attempt(window);
        }
    }

    fn finish_attempt(&self, window: &Postroom) -> bool {
        // Take before invoking. Closing a surface can dispatch more events.
        if let Some(finish) = self.finish.take() {
            let managed = self.managed.take();
            let prepare = self.prepare_finish.take();
            let stopped = managed.as_ref().map_or_else(
                || prepare.as_ref().map_or(Ok(()), |prepare| prepare()),
                |(owner, runtime)| owner.finish(runtime),
            );
            if let Err(error) = stopped {
                self.managed.set(managed);
                self.prepare_finish.set(prepare);
                self.finish.set(Some(finish));
                self.error.set(Some(error));
                return false;
            }
            let error = finish(window, managed.is_some()).err();
            if let Some(error) = &error {
                eprintln!("{error}");
            }
            self.error.set(error);
        }
        true
    }

    pub(super) fn result(&self) -> Result<(), DrainError> {
        self.error.take().map_or(Ok(()), Err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    #[test]
    fn late_vacant_quit_refusal_does_not_authorize_discard_after_b_expires() {
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        let old_scope = (1, None);
        let mut current_scope = old_scope;
        let old_warning = DiscardApproval(Cell::new(None));
        let pending_save = current_scope;
        current_scope = (2, Some("B"));
        assert_eq!(current_scope.1, Some("B"));
        let pending_b = Rc::new(Cell::new(Some("unsaved draft from B")));
        current_scope = (3, None);

        let new_warning = Rc::new(DiscardApproval(Cell::new(None)));
        let approval = new_warning.clone();
        let pending = pending_b.clone();
        ui.on_abandon_unsaved_edits(move || {
            if approval.take(Some(current_scope)) {
                pending.set(None);
            }
        });

        // Deliver the first refusal only after the new vacant scope is bound.
        if old_warning.warn(pending_save, Some(current_scope)) {
            ui.invoke_warn_before_quit();
        }
        assert!(!ui.get_exit_warning_open());
        ui.invoke_abandon_unsaved_edits();
        assert_eq!(pending_b.get(), Some("unsaved draft from B"));

        // Discard still works following an explicit Save refusal for this scope.
        assert!(new_warning.warn(current_scope, Some(current_scope)));
        ui.invoke_abandon_unsaved_edits();
        assert_eq!(pending_b.get(), None);
    }

    #[test]
    fn system_drain_reports_a_lost_managed_receiver_without_using_legacy() {
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dispatch = runtime.block_on(async {
            let (dispatch, _events, task) =
                account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                    crate::controller::runtime::ForegroundPorts::default()
                });
            assert!(dispatch.stop(ExitMode::Save).await);
            assert!(task.await.unwrap().is_none());
            dispatch
        });
        let shutdown = Shutdown::default();
        wire_managed_exit(&shutdown, &ui, None, &dispatch, runtime.handle());
        shutdown.install(|_, managed| {
            assert!(
                managed,
                "a closed dispatcher must not fall through to legacy"
            );
            Ok(())
        });
        shutdown.finish(&ui);
        assert!(matches!(shutdown.result(), Err(DrainError::Unconfirmed)));
    }

    #[test]
    fn legacy_system_drain_reports_a_lost_receiver() {
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        let (commands, receiver) = tokio::sync::mpsc::unbounded_channel();
        drop(receiver);
        assert!(matches!(
            ExitCheck::default().before_stop(&ui, &commands),
            Err(DrainError::Unconfirmed)
        ));
    }

    #[test]
    fn native_quit_and_normal_return_drain_the_same_work_once() {
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        let stop = Rc::new(Shutdown::default());
        let count = Rc::new(Cell::new(0));
        let calls = count.clone();
        let nested = stop.clone();
        stop.install(move |window, managed| {
            assert!(!managed);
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
    fn normal_return_retries_an_unconfirmed_system_drain_before_finalizing() {
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        let stop = Shutdown::default();
        let attempts = Rc::new(Cell::new(0));
        let prepares = attempts.clone();
        stop.prepare_finish(move || {
            prepares.set(prepares.get() + 1);
            if prepares.get() == 1 {
                Err(DrainError::Unconfirmed)
            } else {
                Ok(())
            }
        });
        let finished = Rc::new(Cell::new(false));
        let finalize = finished.clone();
        stop.install(move |_, _| {
            finalize.set(true);
            Ok(())
        });
        stop.finish(&ui);
        assert!(!finished.get());
        stop.finish(&ui);
        stop.finish(&ui);
        stop.result().unwrap();
        assert!(finished.get());
        assert_eq!(attempts.get(), 2);
    }

    #[test]
    fn return_without_destroyed_bounds_retries_and_keeps_a_permanent_error() {
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        let shutdown = Shutdown::default();
        let attempts = Rc::new(Cell::new(0));
        let count = attempts.clone();
        shutdown.prepare_finish(move || {
            count.set(count.get() + 1);
            Err(DrainError::Unconfirmed)
        });
        shutdown.install(|_, _| panic!("unconfirmed saves must not finalize"));
        shutdown.finish_after_event_loop(&ui);
        assert_eq!(attempts.get(), 2);
        assert!(matches!(shutdown.result(), Err(DrainError::Unconfirmed)));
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
