use crate::{
    Postroom, Sender, Ui,
    account_dispatch::{ExitScope, Handle, ManualIntent, ManualSignIn},
    account_runtime::{AccountKey, Activation},
    controller::{
        Command,
        manual_auth::{AttemptId, ManualAuth, Outcome, Request},
    },
};
use local_state::SessionHandle;
use slint::ComponentHandle;
use std::{
    cell::RefCell,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::{runtime, task::AbortHandle};

pub(super) fn wire_legacy(ui: &Postroom, state: &Ui, commands: &Sender) {
    ui.on_login({
        let commands = commands.clone();
        move |server, login, secret| {
            let _ = commands.send(Command::Login {
                server: server.into(),
                login: login.into(),
                secret: secret.into(),
            });
        }
    });
    ui.on_verify_code({
        let (state, commands) = (state.clone(), commands.clone());
        move |code| {
            let _ = commands.send(Command::Verify(
                state.lock().unwrap().view.epoch,
                code.into(),
            ));
        }
    });
    ui.on_cancel_verification({
        let (state, commands) = (state.clone(), commands.clone());
        move || {
            let _ = commands.send(Command::CancelVerification(
                state.lock().unwrap().view.epoch,
            ));
        }
    });
}

type FreezeSource = dyn Fn(&Activation, bool) -> bool;

enum Mode {
    Vacant(Option<AccountKey>),
    Add {
        source: Activation,
        installation: AddInstallation,
        freeze: Box<FreezeSource>,
    },
}

struct Screen {
    scope: ExitScope,
    selected: Option<SessionHandle>,
    revision: u64,
    mode: Mode,
}

impl Screen {
    fn foreground(&self) -> Option<&Activation> {
        match &self.mode {
            Mode::Vacant(_) => None,
            Mode::Add { source, .. } => Some(source),
        }
    }
}

#[derive(Debug)]
pub(super) struct AddInstallation(url::Url);

impl AddInstallation {
    pub(super) fn parse(input: &str) -> Option<Self> {
        mm_client::Client::browser_workspace(input).ok().map(Self)
    }

    pub(super) fn matches_verified_server(&self, server: &str) -> bool {
        self.0.as_str() == server
    }
}

fn allowed_add_installation(input: &str) -> Option<AddInstallation> {
    let installation = AddInstallation::parse(input)?;
    (installation.0.scheme() == "https" || numeric_loopback(installation.0.as_str()))
        .then_some(installation)
}

pub(super) fn handoff_installation(server: &str) -> bool {
    allowed_add_installation(server).is_some()
}

/// Transport eligibility only. The dispatcher and catalog verify the accounts.
pub(super) fn handoff_pair(first: &str, second: &str) -> bool {
    let (Some(first), Some(second)) = (
        allowed_add_installation(first),
        allowed_add_installation(second),
    ) else {
        return false;
    };
    (numeric_loopback(first.0.as_str()) && numeric_loopback(second.0.as_str()))
        || (first.0.scheme() == "https" && second.0.scheme() == "https")
}

fn allowed_add_target(source: &AddInstallation, input: &str) -> Option<AddInstallation> {
    let target = allowed_add_installation(input)?;
    handoff_pair(source.0.as_str(), target.0.as_str()).then_some(target)
}

struct Attempt {
    id: AttemptId,
    intent: ManualIntent,
    add_installation: Option<AddInstallation>,
    request: Option<AbortHandle>,
    frozen: Option<Activation>,
    submitted: bool,
    cancelled: bool,
    failure: Option<String>,
}

impl Drop for Attempt {
    fn drop(&mut self) {
        self.intent.cancel();
        if let Some(request) = self.request.take() {
            request.abort();
        }
    }
}

type AddResume = Box<dyn Fn(&Activation, &dyn Fn())>;

#[derive(Default)]
pub(super) struct ManagedForm {
    add_gate: Arc<AtomicBool>,
    add_resume: Option<AddResume>,
    screen: Option<Screen>,
    auth: ManualAuth,
    attempt: Option<Attempt>,
}

pub(super) enum AddForeground {
    Unrelated,
    Handled,
    Added([SessionHandle; 2]),
}

impl ManagedForm {
    pub(super) fn observe_vacant(
        &mut self,
        ui: &Postroom,
        scope: ExitScope,
        selected: Option<SessionHandle>,
        revision: u64,
        expected_account: Option<AccountKey>,
    ) {
        if self.is_add() {
            return;
        }
        if !self.screen.as_ref().is_some_and(|screen| {
            screen.scope == scope
                && screen.selected == selected
                && screen.revision == revision
                && matches!(&screen.mode, Mode::Vacant(account) if *account == expected_account)
        }) {
            self.clear(ui);
            self.screen = Some(Screen {
                scope,
                selected,
                revision,
                mode: Mode::Vacant(expected_account),
            });
        }
    }

    /// The caller checks preview eligibility and supplies the current catalog
    /// handle/revision. Freeze(true) must queue A's latest edits and freeze A
    /// before returning true. Freeze(false) releases only that same visit.
    pub(super) fn open_add(
        &mut self,
        ui: &Postroom,
        dispatch: &Handle,
        source: Activation,
        selected: SessionHandle,
        revision: u64,
        freeze: impl Fn(&Activation, bool) -> bool + 'static,
    ) -> bool {
        let Some(scope) = dispatch.exit_scope(Some(&source)) else {
            return false;
        };
        if !ui.get_signed_in() || !idle(ui) || self.screen.is_some() {
            return false;
        }
        let Some(installation) = allowed_add_installation(ui.get_server_address().as_str()) else {
            return false;
        };
        self.screen = Some(Screen {
            scope,
            selected: Some(selected),
            revision,
            mode: Mode::Add {
                source,
                installation,
                freeze: Box::new(freeze),
            },
        });
        self.add_gate.store(true, Ordering::Release);
        Feedback::new(ui, true).reset();
        ui.global::<crate::Accounts>().set_adding(true);
        true
    }

    pub(super) fn add_gate(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.add_gate)
    }

    pub(super) fn on_add_resume(&mut self, resume: impl Fn(&Activation, &dyn Fn()) + 'static) {
        self.add_resume = Some(Box::new(resume));
    }

    /// After submit, keep the form until the dispatcher settles the route.
    pub(super) fn cancel_add(&mut self, ui: &Postroom) {
        if !self.is_add() {
            return;
        }
        if let Some(attempt) = self.attempt.as_mut()
            && attempt.submitted
        {
            attempt.cancelled |= attempt.intent.cancel();
            return;
        }
        self.clear(ui);
    }

    /// Call on a confirmed Foreground event instead of clearing a submitted
    /// Add on the intermediate vacant route. A confirmed Add supplies the
    /// exact handles for the subsequent pair verification.
    pub(super) fn observe_add_foreground(
        &mut self,
        ui: &Postroom,
        dispatch: &Handle,
        visit: Option<(&Activation, Option<&SessionHandle>)>,
    ) -> AddForeground {
        if !self.is_add() {
            return AddForeground::Unrelated;
        }
        let submitted = self
            .attempt
            .as_ref()
            .is_some_and(|attempt| attempt.submitted);
        let Some((activation, handle)) = visit else {
            if !submitted {
                self.clear(ui);
            }
            return AddForeground::Handled;
        };
        let Some(scope) = dispatch.exit_scope(Some(activation)) else {
            return AddForeground::Handled;
        };
        let screen = self.screen.as_mut().unwrap();
        let Mode::Add { source, .. } = &mut screen.mode else {
            unreachable!()
        };
        if submitted && restored_source(source, screen.selected.as_ref(), activation, handle) {
            *source = activation.clone();
            screen.scope = scope;
            ui.invoke_keep_accounts_for_restored_source();
            if let Some(error) = self
                .attempt
                .as_mut()
                .and_then(|attempt| attempt.failure.take())
            {
                self.finish_failure(ui, dispatch, error);
            }
        } else if &*source != activation || screen.selected.as_ref() != handle {
            let added = if submitted
                && source.worker_id() != activation.worker_id()
                && let (Some(previous), Some(next)) = (screen.selected.as_ref(), handle)
                && previous != next
            {
                Some([previous.clone(), next.clone()])
            } else {
                None
            };
            self.clear(ui);
            ui.invoke_close_accounts();
            if let Some(pair) = added {
                return AddForeground::Added(pair);
            }
        }
        AddForeground::Handled
    }

    pub(super) fn is_add(&self) -> bool {
        self.screen
            .as_ref()
            .is_some_and(|screen| matches!(&screen.mode, Mode::Add { .. }))
    }

    fn accepts_login_server(&self, server: &str) -> bool {
        match self.screen.as_ref().map(|screen| &screen.mode) {
            Some(Mode::Add { installation, .. }) => {
                allowed_add_target(installation, server).is_some()
            }
            _ => true,
        }
    }

    pub(super) fn clear(&mut self, ui: &Postroom) {
        self.cancel(ui);
        if let Some(Screen {
            mode: Mode::Add { source, .. },
            ..
        }) = &self.screen
        {
            Feedback::new(ui, true).reset();
            ui.global::<crate::Accounts>().set_adding(false);
            let release = || self.add_gate.store(false, Ordering::Release);
            if let Some(resume) = &self.add_resume {
                resume(source, &release);
            } else {
                release();
            }
        }
        self.screen = None;
    }

    pub(super) fn has_attempt(&self) -> bool {
        self.attempt.is_some()
    }

    fn feedback<'a>(&self, ui: &'a Postroom) -> Feedback<'a> {
        Feedback::new(ui, self.is_add())
    }

    fn cancel(&mut self, ui: &Postroom) {
        if let Some(attempt) = self.attempt.take() {
            self.auth.cancel(&attempt.id);
            self.feedback(ui).reset();
        }
    }

    fn current(&self, dispatch: &Handle, id: &AttemptId) -> bool {
        self.attempt
            .as_ref()
            .is_some_and(|attempt| attempt.id.matches(id) && self.route_current(dispatch))
    }

    fn route_current(&self, dispatch: &Handle) -> bool {
        self.screen
            .as_ref()
            .is_some_and(|screen| dispatch.exit_scope(screen.foreground()) == Some(screen.scope))
    }

    fn available(&self, ui: &Postroom) -> bool {
        let visible = if self.is_add() {
            ui.get_account_add_open() && ui.get_signed_in() && !ui.get_account_add_busy()
        } else {
            !ui.get_signed_in()
                && !ui.get_busy()
                && !ui.get_login_catalog_pending()
                && !ui.get_login_catalog_retry()
        };
        self.screen.is_some() && visible && !ui.get_checking_drafts() && !ui.get_exit_warning_open()
    }

    fn begin(
        &mut self,
        dispatch: &Handle,
        server: String,
        login: String,
        secret: String,
    ) -> Option<(AttemptId, Request)> {
        let screen = self.screen.as_ref()?;
        if self.attempt.is_some() {
            return None;
        }
        let (expected, add_installation) = match &screen.mode {
            Mode::Vacant(account) => (account.clone(), None),
            Mode::Add { installation, .. } => {
                (None, Some(allowed_add_target(installation, &server)?))
            }
        };
        let (id, request) = self.auth.begin(expected, server, login, secret);
        let Some(intent) = dispatch.begin_manual_scoped(
            screen.scope,
            id.clone(),
            screen.foreground(),
            screen.selected.clone(),
            screen.revision,
        ) else {
            self.auth.cancel(&id);
            return None;
        };
        self.attempt = Some(Attempt {
            id: id.clone(),
            intent,
            add_installation,
            request: None,
            frozen: None,
            submitted: false,
            cancelled: false,
            failure: None,
        });
        Some((id, request))
    }

    fn finish_failure(&mut self, ui: &Postroom, dispatch: &Handle, error: String) {
        if self.route_current(dispatch) {
            self.finish_current_failure(ui, error);
        } else if self.is_add() {
            if dispatch.exit_scope(None).is_some() {
                self.clear(ui);
                ui.set_error_text(error.into());
            } else if let Some(attempt) = self.attempt.as_mut() {
                // A restored visit may already be in the UI event queue.
                attempt.failure = Some(error);
            }
        }
    }

    fn finish_current_failure(&mut self, ui: &Postroom, error: String) {
        if let Some(Screen {
            mode: Mode::Add { freeze, .. },
            ..
        }) = &self.screen
            && let Some(source) = self
                .attempt
                .as_mut()
                .and_then(|attempt| attempt.frozen.take())
        {
            freeze(&source, false);
        }
        if self
            .attempt
            .as_ref()
            .is_some_and(|attempt| attempt.cancelled)
        {
            self.clear(ui);
        } else {
            self.cancel(ui);
            self.feedback(ui).set_error(error.into());
        }
    }
}

pub(super) fn numeric_loopback(server: &str) -> bool {
    url::Url::parse(server).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.username().is_empty()
            && url.password().is_none()
            && match url.host() {
                Some(url::Host::Ipv4(address)) => address.is_loopback(),
                Some(url::Host::Ipv6(address)) => address.is_loopback(),
                _ => false,
            }
    })
}

fn restored_source(
    source: &Activation,
    selected: Option<&SessionHandle>,
    activation: &Activation,
    handle: Option<&SessionHandle>,
) -> bool {
    source.worker_id() == activation.worker_id() && selected.is_some() && selected == handle
}

pub(super) fn wire_managed(
    ui: &Postroom,
    runtime: &runtime::Handle,
    dispatch: Handle,
    form: Rc<RefCell<ManagedForm>>,
) {
    ui.on_login({
        let (window, runtime, dispatch, form) = (
            ui.as_weak(),
            runtime.clone(),
            dispatch.clone(),
            form.clone(),
        );
        move |server, login, secret| {
            let Some(ui) = window.upgrade() else { return };
            if !form.borrow().available(&ui) || form.borrow().feedback(&ui).mfa_required() {
                return;
            }
            if !form.borrow().accepts_login_server(server.as_str()) {
                form.borrow()
                    .feedback(&ui)
                    .set_error("Enter an HTTPS server address.".into());
                return;
            }
            let started =
                form.borrow_mut()
                    .begin(&dispatch, server.into(), login.into(), secret.into());
            if let Some((id, request)) = started {
                execute(&ui, &runtime, &dispatch, &form, id, request, "Signing in…");
            }
        }
    });
    ui.on_verify_code({
        let (window, runtime, dispatch, form) = (
            ui.as_weak(),
            runtime.clone(),
            dispatch.clone(),
            form.clone(),
        );
        move |code| {
            let Some(ui) = window.upgrade() else { return };
            if !form.borrow().available(&ui) {
                return;
            }
            let (id, request) = {
                let mut form = form.borrow_mut();
                let Some(attempt) = form.attempt.as_ref() else {
                    return;
                };
                let id = attempt.id.clone();
                if !form.current(&dispatch, &id) {
                    return;
                }
                let request = form.auth.verify(&id, code.into());
                (id, request)
            };
            if let Some(request) = request {
                execute(
                    &ui,
                    &runtime,
                    &dispatch,
                    &form,
                    id,
                    request,
                    "Verifying code…",
                );
            }
        }
    });
    wire_cancel_verification(ui, form, move |form| {
        form.attempt
            .as_ref()
            .is_some_and(|attempt| form.current(&dispatch, &attempt.id))
    });
}

fn wire_cancel_verification(
    ui: &Postroom,
    form: Rc<RefCell<ManagedForm>>,
    current: impl Fn(&ManagedForm) -> bool + 'static,
) {
    let window = ui.as_weak();
    ui.on_cancel_verification(move || {
        let Some(ui) = window.upgrade() else { return };
        let mut form = form.borrow_mut();
        if !ui.get_checking_drafts() && !ui.get_exit_warning_open() && current(&form) {
            if form.is_add() {
                form.cancel_add(&ui);
            } else if !ui.get_signed_in() {
                form.cancel(&ui);
            }
        }
    });
}

#[cfg(test)]
fn add_cancellation_form_for_test(
    ui: &Postroom,
    source: Activation,
    resume: impl Fn(&Activation, &dyn Fn()) + 'static,
) -> ManagedForm {
    let mut form = ManagedForm {
        screen: Some(Screen {
            scope: ExitScope::for_test(1),
            selected: None,
            revision: 1,
            mode: Mode::Add {
                source,
                installation: allowed_add_installation("http://127.0.0.1").unwrap(),
                freeze: Box::new(|_, freeze| {
                    assert!(!freeze);
                    true
                }),
            },
        }),
        ..Default::default()
    };
    form.add_gate.store(true, Ordering::Release);
    form.on_add_resume(resume);
    ui.set_signed_in(true);
    ui.global::<crate::Accounts>().set_adding(true);
    form
}

#[cfg(test)]
pub(super) fn wire_add_mfa_cancel_for_test(
    ui: &Postroom,
    source: Activation,
    resume: impl Fn(&Activation, &dyn Fn()) + 'static,
) -> Arc<AtomicBool> {
    let form = add_cancellation_form_for_test(ui, source, resume);
    let gate = form.add_gate();
    ui.set_account_add_mfa_required(true);
    wire_cancel_verification(ui, Rc::new(RefCell::new(form)), |_| true);
    gate
}

#[cfg(test)]
pub(super) fn cancel_submitted_add_for_test(
    ui: &Postroom,
    source: Activation,
    dispatch: &Handle,
    resume: impl Fn(&Activation, &dyn Fn()) + 'static,
) -> (Arc<AtomicBool>, Box<dyn FnOnce(&Postroom)>) {
    let mut form = add_cancellation_form_for_test(ui, source.clone(), resume);
    let (id, _) = form.auth.begin(
        None,
        "http://127.0.0.1:1".into(),
        "synthetic".into(),
        "synthetic".into(),
    );
    // The vacant dispatcher supplies a real cancellation ticket. The fixture
    // models its reply with the same-route branch, without starting a worker.
    let intent = dispatch.begin_manual(id.clone(), None, None, 0).unwrap();
    form.attempt = Some(Attempt {
        id,
        intent,
        add_installation: None,
        request: None,
        frozen: Some(source),
        submitted: true,
        cancelled: false,
        failure: None,
    });
    let gate = form.add_gate();
    form.cancel_add(ui);
    assert!(form.attempt.as_ref().unwrap().cancelled);
    (
        gate,
        Box::new(move |ui| form.finish_current_failure(ui, "cancelled".into())),
    )
}

fn idle(ui: &Postroom) -> bool {
    !ui.get_busy() && !ui.get_checking_drafts() && !ui.get_exit_warning_open()
}

// Workspace snapshots own the ordinary sign-in fields. Keep Add feedback in
// its own fields even while the dispatcher restores A after a rejected transfer.
struct Feedback<'a> {
    ui: &'a Postroom,
    add: bool,
}

impl<'a> Feedback<'a> {
    fn new(ui: &'a Postroom, add: bool) -> Self {
        Self { ui, add }
    }

    fn reset(&self) {
        self.set_busy(false);
        self.set_mfa_required(false);
        self.set_error("".into());
        self.set_status("".into());
    }

    fn mfa_required(&self) -> bool {
        if self.add {
            self.ui.get_account_add_mfa_required()
        } else {
            self.ui.get_mfa_required()
        }
    }

    fn set_busy(&self, value: bool) {
        if self.add {
            self.ui.set_account_add_busy(value)
        } else {
            self.ui.set_busy(value)
        }
    }

    fn set_mfa_required(&self, value: bool) {
        if self.add {
            self.ui.set_account_add_mfa_required(value)
        } else {
            self.ui.set_mfa_required(value)
        }
    }

    fn set_error(&self, value: slint::SharedString) {
        if self.add {
            self.ui.set_account_add_error(value)
        } else {
            self.ui.set_error_text(value)
        }
    }

    fn set_status(&self, value: slint::SharedString) {
        if self.add {
            self.ui.set_account_add_status(value)
        } else {
            self.ui.set_status_text(value)
        }
    }
}

fn execute(
    ui: &Postroom,
    runtime: &runtime::Handle,
    dispatch: &Handle,
    form: &Rc<RefCell<ManagedForm>>,
    id: AttemptId,
    request: Request,
    status: &str,
) {
    let feedback = form.borrow().feedback(ui);
    feedback.set_busy(true);
    feedback.set_error("".into());
    feedback.set_status(status.into());
    let (window, runtime, dispatch, state) = (
        ui.as_weak(),
        runtime.clone(),
        dispatch.clone(),
        form.clone(),
    );
    if slint::spawn_local(async move {
        if !state.borrow().current(&dispatch, &id) {
            return;
        }
        let task = runtime.spawn(request.execute());
        if let Some(attempt) = state.borrow_mut().attempt.as_mut() {
            attempt.request = Some(task.abort_handle());
        }
        let result = task.await;
        let submitted = {
            let Some(ui) = window.upgrade() else { return };
            let mut form = state.borrow_mut();
            if !form.current(&dispatch, &id) {
                return;
            }
            let feedback = form.feedback(&ui);
            match result
                .ok()
                .and_then(|completion| form.auth.complete(completion))
            {
                Some((_, Outcome::Challenge(error))) => {
                    feedback.set_mfa_required(true);
                    feedback.set_busy(false);
                    feedback.set_status("".into());
                    if let Some(error) = error {
                        feedback.set_error(error.to_string().into());
                    }
                    return;
                }
                Some((_, Outcome::Failed(error))) => {
                    form.cancel(&ui);
                    feedback.set_error(error.to_string().into());
                    return;
                }
                Some((_, Outcome::Verified)) => form.auth.take_verified(&id).and_then(|client| {
                    let frozen = if let Some(Screen {
                        mode:
                            Mode::Add {
                                source,
                                installation: origin,
                                freeze,
                            },
                        ..
                    }) = &form.screen
                    {
                        let installation = form.attempt.as_ref()?.add_installation.as_ref()?;
                        if !installation.matches_verified_server(client.server())
                            || !handoff_pair(origin.0.as_str(), client.server())
                            || !freeze(source, true)
                        {
                            return None;
                        }
                        Some(source.clone())
                    } else {
                        None
                    };
                    let attempt = form.attempt.as_mut()?;
                    attempt.frozen = frozen;
                    let reply = dispatch.submit_manual(&mut attempt.intent, &id, client);
                    attempt.submitted = reply.is_some();
                    reply
                }),
                None => None,
            }
        };
        let error = match submitted {
            Some(reply) => match reply.await {
                // Both successful outcomes publish a visit before worker snapshots.
                Ok(Ok(Some(ManualSignIn::Remembered(_) | ManualSignIn::SessionOnly(_)))) => return,
                Ok(Err(error)) => error,
                _ => "The sign-in could not be completed. Try again.".to_owned(),
            },
            None => "The sign-in selection changed. Try again.".to_owned(),
        };
        let Some(ui) = window.upgrade() else { return };
        let mut form = state.borrow_mut();
        if form
            .attempt
            .as_ref()
            .is_some_and(|attempt| attempt.id.matches(&id))
        {
            form.finish_failure(&ui, &dispatch, error);
        }
    })
    .is_err()
    {
        form.borrow_mut().cancel(ui);
        form.borrow()
            .feedback(ui)
            .set_error("Couldn’t start sign-in.".into());
    }
}

#[cfg(test)]
pub(crate) fn execute_add_at_fixture_installation(
    ui: &Postroom,
    runtime: &runtime::Handle,
    dispatch: &Handle,
    form: &Rc<RefCell<ManagedForm>>,
    submitted_installation: String,
    verified_installation: String,
    token: String,
) {
    let (id, request) = form
        .borrow_mut()
        .begin(dispatch, submitted_installation, String::new(), token)
        .expect("fixture Add must start");
    execute(
        ui,
        runtime,
        dispatch,
        form,
        id,
        request.at_fixture_installation(verified_installation),
        "Signing in…",
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{account_dispatch, controller::runtime::ForegroundPorts};

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered sign-in controls"]
    fn held_draft_recovery_shows_localized_retry_at_compact_size() {
        use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
        use slint::{
            PhysicalSize,
            platform::{PointerEventButton, WindowEvent},
        };
        use std::{cell::Cell, time::Duration};

        const HELD: &str = "A controller still owns this account’s drafts.";
        i_slint_backend_testing::init_no_event_loop();
        for (language, message, sign_in, fields) in [
            (
                "en",
                "Couldn’t finish signing in. Wait a moment, re-enter your password or token, then select Sign in.",
                "Sign in",
                ["Server address", "Username or email", "Password"],
            ),
            (
                "ru",
                "Не удалось завершить вход. Подождите, заново введите пароль или токен и нажмите «Войти».",
                "Войти",
                ["Адрес сервера", "Логин или почта", "Пароль"],
            ),
        ] {
            for adding in [false, true] {
                let ui = Postroom::new().unwrap();
                slint::select_bundled_translation(language)
                    .expect("Postroom must bundle the selected sign-in language");
                ui.window().set_size(PhysicalSize::new(640, 500));
                ui.show().unwrap();
                let frame = || mock_elapsed_time(Duration::from_millis(35));
                ui.set_signed_in(adding);
                frame();
                if adding {
                    ui.invoke_open_accounts();
                    assert!(ui.get_accounts_open());
                    ui.global::<crate::Accounts>().set_adding(true);
                    frame();
                    assert!(ui.get_account_add_open());
                }
                Feedback::new(&ui, adding).set_error(HELD.into());
                frame();

                let find = |label, role| {
                    ElementHandle::find_by_accessible_label(&ui, label)
                        .find(|element| element.accessible_role() == Some(role))
                        .unwrap_or_else(|| panic!("missing {label} in {language}, Add = {adding}"))
                };
                let notice = find(message, AccessibleRole::Text);
                let submit = find(sign_in, AccessibleRole::Button);
                for element in [&notice, &submit] {
                    let position = element.absolute_position();
                    let size = element.size();
                    assert!(size.height > 0. && position.y >= 0.);
                    assert!(position.y + size.height <= 500.);
                }
                assert!(
                    ElementHandle::find_by_accessible_label(&ui, HELD)
                        .next()
                        .is_none()
                );
                assert_eq!(submit.accessible_enabled(), Some(false));

                let attempts = Rc::new(Cell::new(0));
                let count = attempts.clone();
                ui.on_login(move |_, _, _| count.set(count.get() + 1));
                for (label, input) in fields.into_iter().zip([
                    "http://127.0.0.1:8123",
                    "fixture-user",
                    "synthetic-password",
                ]) {
                    find(label, AccessibleRole::TextInput)
                        .mock_single_click(PointerEventButton::Left);
                    frame();
                    ui.window()
                        .dispatch_event(WindowEvent::KeyPressed { text: input.into() });
                    ui.window()
                        .dispatch_event(WindowEvent::KeyReleased { text: input.into() });
                    frame();
                }
                let submit = find(sign_in, AccessibleRole::Button);
                assert_eq!(submit.accessible_enabled(), Some(true));
                submit.invoke_accessible_default_action();
                assert_eq!(attempts.get(), 1);
                ui.hide().unwrap();
            }
        }
        slint::select_bundled_translation("en").unwrap();
    }

    #[test]
    fn add_only_allows_numeric_loopback_http_origins() {
        for allowed in ["http://127.0.0.1:8080/", "https://[::1]:8443/team"] {
            assert!(numeric_loopback(allowed));
        }
        for denied in [
            "http://localhost:8080/",
            "http://127.0.0.1.example/",
            "http://192.0.2.1/",
            "http://user:secret@127.0.0.1/",
            "ftp://127.0.0.1/",
        ] {
            assert!(!numeric_loopback(denied));
        }
    }

    #[test]
    fn verified_add_client_must_match_the_canonical_installation() {
        let target = allowed_add_installation("http://127.0.0.1:8123/a/api/v4/").unwrap();
        assert!(target.matches_verified_server("http://127.0.0.1:8123/a"));
        for different in [
            "http://127.0.0.1:8124/a",
            "http://127.0.0.1:8123/b",
            "http://127.0.0.1:8123/a?team=example",
            "https://127.0.0.1:8123/a",
        ] {
            assert!(!target.matches_verified_server(different));
        }
        assert!(allowed_add_installation("https://chat.example.invalid/a").is_some());
        assert!(handoff_pair(
            "https://a.example.invalid/a",
            "https://b.example.invalid/a"
        ));
        assert!(!handoff_pair(
            "https://a.example.invalid/a",
            "http://127.0.0.1/a"
        ));
        assert!(handoff_pair(
            "https://a.example.invalid/a",
            "https://a.example.invalid/a/api/v4/"
        ));
        assert!(handoff_pair("http://127.0.0.1/a", "https://127.0.0.1/a"));
        assert!(allowed_add_installation("http://localhost/a").is_none());
        assert!(allowed_add_installation("http://chat.example.invalid/a").is_none());
        assert!(allowed_add_installation("http://user@127.0.0.1/a").is_none());
    }

    #[test]
    fn add_return_requires_the_original_worker_and_exact_session_handle() {
        use crate::account_runtime::AccountRuntime;

        let handle = |generation: &str| -> SessionHandle {
            serde_json::from_value(serde_json::json!({
                "account": "a".repeat(64),
                "generation": generation.repeat(64),
            }))
            .unwrap()
        };
        let a_handle = handle("1");
        let mut registry = AccountRuntime::<(), ()>::default();
        let a = registry
            .reserve(AccountKey::new("http://127.0.0.1:1", "same"), ())
            .unwrap();
        let b = registry
            .reserve(AccountKey::new("http://127.0.0.1:2", "same"), ())
            .unwrap();
        let a1 = registry.prepare_activation(&a).unwrap();
        let b1 = registry.prepare_activation(&b).unwrap();
        let a2 = registry.prepare_activation(&a).unwrap();
        assert_ne!(a1, a2);
        assert!(restored_source(&a1, Some(&a_handle), &a2, Some(&a_handle)));
        assert!(!restored_source(&a1, Some(&a_handle), &b1, Some(&a_handle)));
        assert!(!restored_source(
            &a1,
            Some(&a_handle),
            &a2,
            Some(&handle("2"))
        ));
        assert!(!restored_source(&a1, Some(&a_handle), &a2, None));
    }

    #[test]
    fn add_keeps_mfa_feedback_when_a_renders_and_cancel_closes_only_add() {
        use crate::account_runtime::AccountRuntime;

        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        let mut registry = AccountRuntime::<(), ()>::default();
        let id = registry
            .reserve(AccountKey::new("http://127.0.0.1:1", "fixture"), ())
            .unwrap();
        let mut form = ManagedForm {
            screen: Some(Screen {
                scope: ExitScope::for_test(1),
                selected: None,
                revision: 1,
                mode: Mode::Add {
                    source: registry.prepare_activation(&id).unwrap(),
                    installation: allowed_add_installation("http://127.0.0.1").unwrap(),
                    freeze: Box::new(|_, _| panic!("unsubmitted Add must not freeze A")),
                },
            }),
            ..Default::default()
        };
        ui.show().unwrap();
        let frame =
            || i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(32));
        ui.set_signed_in(true);
        frame();
        ui.invoke_open_accounts();
        ui.global::<crate::Accounts>().set_adding(true);
        assert!(ui.get_account_add_open());
        ui.set_account_add_mfa_required(true);
        ui.set_account_add_error("retry code".into());
        ui.set_mfa_required(false);
        ui.set_error_text("workspace feedback".into());
        // Retiring A before the dispatcher confirms its replacement renders
        // a vacant workspace. The same Add popup must remain visible.
        ui.set_signed_in(false);
        frame();
        assert!(ui.get_account_add_open());
        assert!(ui.get_account_add_mfa_required());
        assert_eq!(ui.get_account_add_error().as_str(), "retry code");
        ui.set_signed_in(true);
        frame();
        form.cancel_add(&ui);
        frame();
        assert!(ui.get_signed_in());
        assert!(ui.get_accounts_open());
        assert!(ui.get_account_add_error().is_empty());
        assert!(!ui.get_account_add_mfa_required());
        assert_eq!(ui.get_error_text().as_str(), "workspace feedback");
        assert!(!ui.global::<crate::Accounts>().get_adding());
        assert!(form.screen.is_none());
        ui.hide().unwrap();
    }

    #[test]
    fn cancelled_add_keeps_accounts_focus_when_the_first_restored_frame_arrives() {
        use i_slint_core::accessibility::AccessibleStringProperty;
        use i_slint_core::window::WindowInner;

        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        slint::select_bundled_translation("en").unwrap();
        ui.show().unwrap();
        let frame =
            || i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(32));
        ui.set_signed_in(true);
        frame();
        ui.invoke_open_accounts();
        let accounts = ui.global::<crate::Accounts>();
        accounts.set_adding(true);
        frame();
        ui.set_signed_in(false);
        frame();
        assert!(ui.get_account_add_open());

        // Restore publishes the exact A visit before its first signed-in snapshot.
        ui.invoke_keep_accounts_for_restored_source();
        accounts.set_adding(false);
        frame();
        ui.set_draft("last text from A".into());
        ui.set_signed_in(true);
        frame();
        assert!(ui.get_accounts_open());
        assert!(!ui.get_account_add_open());
        assert_eq!(ui.get_draft().as_str(), "last text from A");
        let focused = WindowInner::from_pub(ui.window())
            .focus_item
            .borrow()
            .upgrade()
            .unwrap();
        assert_eq!(
            focused
                .accessible_string_property(AccessibleStringProperty::Label)
                .as_deref(),
            Some("Close accounts")
        );

        ui.set_signed_in(false);
        frame();
        assert!(
            !ui.get_accounts_open(),
            "a subsequent sign-out has its normal focus boundary"
        );
        ui.hide().unwrap();
    }

    #[test]
    fn managed_callbacks_replace_legacy_and_cancel_the_original_attempt() {
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        let (legacy, mut commands) = tokio::sync::mpsc::unbounded_channel();
        wire_legacy(&ui, &Ui::default(), &legacy);
        ui.invoke_login(
            "http://127.0.0.1:1".into(),
            "fixture".into(),
            "secret".into(),
        );
        ui.invoke_verify_code("123456".into());
        ui.invoke_cancel_verification();
        assert!(matches!(
            commands.try_recv().unwrap(),
            Command::Login { .. }
        ));
        assert!(matches!(
            commands.try_recv().unwrap(),
            Command::Verify(0, _)
        ));
        assert!(matches!(
            commands.try_recv().unwrap(),
            Command::CancelVerification(0)
        ));

        let runtime = runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _entered = runtime.enter();
        let (dispatch, _events, _task) =
            account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                ForegroundPorts::default()
            });
        let form = Rc::new(RefCell::new(ManagedForm::default()));
        wire_managed(&ui, runtime.handle(), dispatch.clone(), form.clone());

        // No published vacant screen yet. The callback cannot use the legacy queue.
        ui.invoke_login(
            "http://127.0.0.1:1".into(),
            "fixture".into(),
            "secret".into(),
        );
        assert!(!form.borrow().has_attempt());
        assert!(commands.try_recv().is_err());

        form.borrow_mut()
            .observe_vacant(&ui, ExitScope::for_test(1), None, 0, None);
        ui.invoke_login(
            "http://127.0.0.1:1".into(),
            "fixture".into(),
            "secret".into(),
        );
        assert!(!form.borrow().has_attempt());
        assert!(commands.try_recv().is_err());

        let scope = dispatch.exit_scope(None).unwrap();
        form.borrow_mut().observe_vacant(&ui, scope, None, 0, None);
        let begin = || {
            // Hold the original request before network execution.
            form.borrow_mut()
                .begin(
                    &dispatch,
                    "http://127.0.0.1:1".into(),
                    "fixture".into(),
                    "secret".into(),
                )
                .unwrap()
        };
        let (old, _held) = begin();
        ui.set_mfa_required(true);
        ui.invoke_cancel_verification();
        assert!(!ui.get_mfa_required());
        let (current, _request) = begin();
        assert!(!form.borrow().current(&dispatch, &old));
        assert!(form.borrow().current(&dispatch, &current));
        assert!(commands.try_recv().is_err());
    }
}
