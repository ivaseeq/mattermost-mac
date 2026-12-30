use std::{
    cell::RefCell,
    collections::VecDeque,
    rc::Rc,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

use mm_client::{
    Client, MAX_NOTIFICATIONS, NOTIFICATION_LIFETIME, NotificationEvent, NotificationInbox,
    PreparedNotification,
};
use slint::{ComponentHandle, Timer, TimerMode};
use tokio::{
    runtime::Handle,
    sync::{Mutex, mpsc},
    task::AbortHandle,
};
use uuid::Uuid;

use crate::{
    ClientSlot, Command, MediaPreview, Navigation, Postroom, Sender, Ui, account_dispatch,
    account_runtime::Activation, controller::runtime::ForegroundPorts, native_unobscured,
    next_navigation,
};

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos::Center;

#[cfg(not(target_os = "macos"))]
struct Center;
#[cfg(not(target_os = "macos"))]
impl Center {
    fn new(_: mpsc::UnboundedSender<Response>) -> Option<Self> {
        None
    }
    fn ask(&self, _: u64) {}
    fn check(&self, _: u64) {}
    fn show(&self, _: u64, _: PreparedNotification) {}
    fn clear(&self) {}
    fn remove(&self, _: Uuid) {}
    fn badge(&self, _: u64) {}
    fn bounce(&self) {}
}

pub(crate) trait Presenter {
    fn deliver(&self, serial: u64, alert: PreparedNotification);
    fn discard(&self, key: Uuid);
    fn clear(&self);
    fn badge(&self, count: u64);
}

impl Presenter for Center {
    fn deliver(&self, serial: u64, alert: PreparedNotification) {
        self.show(serial, alert);
    }
    fn discard(&self, key: Uuid) {
        self.remove(key);
    }

    fn clear(&self) {
        Center::clear(self);
    }

    fn badge(&self, count: u64) {
        Center::badge(self, count);
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
enum Response {
    Permission(u64, bool, bool),
    Prepared(
        u64,
        NotificationEvent,
        Option<(PreparedNotification, String)>,
    ),
    Shown(u64, Uuid, bool),
    Open(Uuid),
    Badge(u64, u64, u64),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Consent {
    #[default]
    Off,
    Requesting,
    Allowed,
    Denied,
}

#[derive(Clone, Debug)]
pub(crate) struct AccessRevision(Arc<std::sync::Mutex<Option<u64>>>);

impl Default for AccessRevision {
    fn default() -> Self {
        Self(Arc::new(std::sync::Mutex::new(Some(0))))
    }
}

impl PartialEq for AccessRevision {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl AccessRevision {
    pub(crate) fn set(&self, revision: u64) {
        if let Some(current) = self.0.lock().unwrap().as_mut() {
            *current = revision;
        }
    }

    pub(crate) fn retire(self) {
        *self.0.lock().unwrap() = None;
    }

    fn while_current<T>(&self, revision: u64, apply: impl FnOnce() -> T) -> Option<T> {
        let current = self.0.lock().unwrap();
        (*current == Some(revision)).then(apply)
    }
}

#[derive(Clone, Copy)]
struct Scope {
    epoch: u64,
    membership: u64,
    preview_posts: Option<u64>,
}

impl Scope {
    fn matches(self, view: &crate::controller::Snapshot) -> bool {
        view.signed_in
            && self.epoch == view.epoch
            && self.membership == view.membership_revision
            && self
                .preview_posts
                .is_none_or(|posts| posts == view.post_revision)
    }

    fn authorize<T>(
        self,
        view: &crate::controller::Snapshot,
        apply: impl FnOnce() -> T,
    ) -> Option<T> {
        if !self.matches(view) {
            return None;
        }
        view.notification_access
            .as_ref()?
            .while_current(self.membership, apply)
    }
}

struct Route {
    key: Uuid,
    post: String,
    expires: Instant,
}

#[derive(Default)]
struct Session {
    epoch: Option<u64>,
    membership: u64,
    posts: u64,
    serial: u64,
    consent: Consent,
    suspended: bool,
    preview: bool,
    sound: bool,
    bounce: bool,
    dock: bool,
    inbox: Option<Arc<Mutex<NotificationInbox>>>,
    prepare: Option<AbortHandle>,
    routes: VecDeque<Route>,
    next_permission: Option<Instant>,
    next_badge: Option<Instant>,
    badge_job: Option<AbortHandle>,
    badge_request: u64,
    badge: u64,
}

impl Session {
    fn scope(&self) -> Option<Scope> {
        if self.suspended {
            return None;
        }
        Some(Scope {
            epoch: self.epoch?,
            membership: self.membership,
            preview_posts: self.preview.then_some(self.posts),
        })
    }

    fn accepts(&self, serial: u64) -> bool {
        !self.suspended && self.serial == serial && self.consent == Consent::Allowed
    }

    fn authorization(&mut self, serial: u64, requested: bool, allowed: bool) -> bool {
        if self.suspended || self.serial != serial {
            return false;
        }
        if requested && self.consent == Consent::Requesting {
            self.consent = if allowed {
                Consent::Allowed
            } else {
                Consent::Denied
            };
            return true;
        }
        if !requested && self.consent == Consent::Allowed && !allowed {
            self.consent = Consent::Denied;
            return true;
        }
        false
    }

    fn present(
        &mut self,
        center: &impl Presenter,
        serial: u64,
        alert: PreparedNotification,
        post: String,
        is_focused: bool,
    ) {
        if !self.accepts(serial) || is_focused {
            return;
        }
        if self.routes.len() == MAX_NOTIFICATIONS
            && let Some(route) = self.routes.pop_front()
        {
            center.discard(route.key);
        }
        self.routes.push_back(Route {
            key: alert.key,
            post,
            expires: Instant::now() + NOTIFICATION_LIFETIME,
        });
        center.deliver(serial, alert);
    }

    fn take(&mut self, center: &impl Presenter, key: Uuid) -> Option<String> {
        center.discard(key);
        if self.suspended || self.consent != Consent::Allowed {
            return None;
        }
        let index = self.routes.iter().position(|route| route.key == key)?;
        let route = self.routes.remove(index)?;
        (Instant::now() < route.expires).then_some(route.post)
    }

    fn did_present(
        &mut self,
        center: &impl Presenter,
        serial: u64,
        key: Uuid,
        success: bool,
    ) -> bool {
        let known = self.routes.iter().any(|route| route.key == key);
        if !self.accepts(serial) || !success || !known {
            self.routes.retain(|route| route.key != key);
            center.discard(key);
            return false;
        }
        true
    }

    fn expire(&mut self, center: &impl Presenter) {
        let now = Instant::now();
        while self
            .routes
            .front()
            .is_some_and(|route| route.expires <= now)
        {
            if let Some(route) = self.routes.pop_front() {
                center.discard(route.key);
            }
        }
    }

    fn take_current(
        &mut self,
        center: &impl Presenter,
        key: Uuid,
        current: bool,
    ) -> Option<String> {
        if !current {
            return None;
        }
        self.take(center, key)
    }

    fn update_badge(
        &mut self,
        center: &impl Presenter,
        serial: u64,
        request: u64,
        badge: Option<u64>,
    ) {
        if self.suspended || self.serial != serial || self.badge_request != request {
            return;
        }
        self.badge_job = None;
        if let Some(badge) = badge
            && self.dock
            && badge != self.badge
        {
            center.badge(badge);
            self.badge = badge;
        }
    }

    fn set_preview(&mut self, center: &impl Presenter, enabled: bool) {
        if self.preview != enabled {
            self.preview = enabled;
            self.invalidate(center);
        }
    }

    fn set_dock(&mut self, center: &impl Presenter, enabled: bool) {
        if self.dock == enabled {
            return;
        }
        self.dock = enabled;
        self.badge_request = self.badge_request.wrapping_add(1);
        if let Some(task) = self.badge_job.take() {
            task.abort();
        }
        self.next_badge = None;
        if !enabled {
            self.badge = 0;
            center.badge(0);
        }
    }

    /// A busy visit can become current again without changing its account or epoch.
    fn set_suspended(&mut self, center: &(impl Presenter + ?Sized), suspended: bool) -> bool {
        let discard_events = self.suspended || suspended;
        if suspended && !self.suspended {
            self.invalidate(center);
            if self.consent == Consent::Requesting {
                self.consent = Consent::Off;
            }
        }
        self.suspended = suspended;
        discard_events
    }

    fn retire_suspended_queue<T>(&self, events: &mut mpsc::Receiver<T>) -> Option<u64> {
        if !self.suspended {
            return None;
        }
        discard_queued(events);
        Some(self.serial)
    }

    fn resume_if_suspended(&mut self, serial: u64) {
        if self.serial == serial {
            self.suspended = false;
        }
    }

    fn reset(&mut self, center: &(impl Presenter + ?Sized)) {
        self.invalidate(center);
        *self = Self {
            serial: self.serial,
            ..Default::default()
        };
    }

    fn invalidate(&mut self, center: &(impl Presenter + ?Sized)) {
        if let Some(task) = self.prepare.take() {
            task.abort();
        }
        if let Some(task) = self.badge_job.take() {
            task.abort();
        }
        self.serial = self.serial.wrapping_add(1);
        self.routes.clear();
        self.next_badge = None;
        self.next_permission = None;
        self.badge = 0;
        center.badge(0);
        center.clear();
    }
}

pub(crate) type Events = mpsc::Receiver<(u64, u64, NotificationEvent)>;

enum Destination {
    Legacy(Sender),
    Managed(account_dispatch::Handle, Activation),
}

struct Binding {
    state: Ui,
    slot: ClientSlot,
    navigation: Navigation,
    destination: Destination,
    events: Events,
}

fn workspace_available(state: &crate::UiState) -> bool {
    !state.switching_account && !state.adding_account.load(Ordering::Acquire) && !state.view.busy
}

fn discard_queued<T>(events: &mut mpsc::Receiver<T>) {
    for _ in 0..events.len() {
        if events.try_recv().is_err() {
            break;
        }
    }
}

impl Binding {
    fn owns_visit(&self) -> bool {
        match &self.destination {
            Destination::Legacy(_) => true,
            Destination::Managed(dispatch, activation) => dispatch.is_foreground(activation),
        }
    }

    fn is_current(&self) -> bool {
        self.owns_visit()
            && (matches!(&self.destination, Destination::Legacy(_))
                || workspace_available(&self.state.lock().unwrap()))
    }

    fn discard_events(&mut self) {
        discard_queued(&mut self.events);
    }

    fn is_managed_visit(&self, activation: &Activation) -> bool {
        matches!(&self.destination, Destination::Managed(_, visit) if visit == activation)
            && self.owns_visit()
    }

    fn checked_snapshot(
        &self,
        expected: &(Client, u64),
        scope: Scope,
    ) -> Option<Arc<crate::controller::Snapshot>> {
        if !self.is_current() {
            return None;
        }
        let (client, epoch) = expected;
        let view = self.state.lock().unwrap().view.clone();
        if epoch != &scope.epoch
            || view.server != client.server()
            || view.account != client.me().username
            || !self
                .slot
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|(active, current)| {
                    current == epoch
                        && active.server() == client.server()
                        && active.me().id == client.me().id
                })
        {
            return None;
        }
        Some(view)
    }

    fn with_access<T>(
        &self,
        expected: &(Client, u64),
        scope: Option<Scope>,
        apply: impl FnOnce() -> T,
    ) -> Option<T> {
        let scope = scope?;
        let view = self.checked_snapshot(expected, scope)?;
        scope.authorize(&view, apply)
    }

    fn permits(&self, expected: &(Client, u64), scope: Option<Scope>) -> bool {
        self.with_access(expected, scope, || ()).is_some()
    }

    fn present_prepared(
        &self,
        expected: &(Client, u64),
        session: &mut Session,
        presenter: &impl Presenter,
        serial: u64,
        (mut alert, post): (PreparedNotification, String),
        is_focused: bool,
    ) {
        alert.sound &= session.sound;
        let _ = self.with_access(expected, session.scope(), || {
            session.present(presenter, serial, alert, post, is_focused);
        });
    }

    fn open(
        &self,
        window: &Postroom,
        expected: &(Client, u64),
        scope: Option<Scope>,
        post: String,
    ) {
        let sent = self.with_access(expected, scope, || {
            queue_open(
                &self.state,
                &self.slot,
                &self.navigation,
                expected,
                post,
                |command| match &self.destination {
                    Destination::Legacy(commands) => commands.send(command).is_ok(),
                    Destination::Managed(dispatch, activation) => {
                        dispatch.foreground(activation, command)
                    }
                },
            )
        });
        if sent == Some(true) {
            retire_open_surfaces(window);
        }
    }
}

#[cfg(not(test))]
type AlertsPresenter = Center;
#[cfg(test)]
type AlertsPresenter = dyn Presenter;

pub struct Alerts {
    timer: Timer,
    session: Rc<RefCell<Session>>,
    center: Option<Rc<AlertsPresenter>>,
    binding: Rc<RefCell<Option<Binding>>>,
}

impl Alerts {
    #[cfg(test)]
    pub(crate) fn for_test(presenter: Rc<dyn Presenter>) -> Self {
        Self {
            timer: Timer::default(),
            session: Rc::new(RefCell::new(Session::default())),
            center: Some(presenter),
            binding: Rc::new(RefCell::new(None)),
        }
    }

    #[cfg(test)]
    pub(crate) fn bound_activation_for_test(&self) -> Option<Activation> {
        let binding = self.binding.borrow();
        match &binding.as_ref()?.destination {
            Destination::Managed(_, activation) => Some(activation.clone()),
            Destination::Legacy(_) => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn receiver_is_closed_for_test(&self) -> Option<bool> {
        self.binding
            .borrow()
            .as_ref()
            .map(|binding| binding.events.is_closed())
    }

    /// Bind the receiver made for this activation's notification sender.
    pub(crate) fn bind_managed(
        &self,
        window: &Postroom,
        state: &Ui,
        ports: &ForegroundPorts,
        dispatch: &account_dispatch::Handle,
        activation: &Activation,
        events: Events,
    ) {
        self.unbind(window);
        if self.center.is_some() && dispatch.is_foreground(activation) {
            self.binding.replace(Some(Binding {
                state: state.clone(),
                slot: ports.slot.clone(),
                navigation: ports.navigation.clone(),
                destination: Destination::Managed(dispatch.clone(), activation.clone()),
                events,
            }));
        }
    }

    /// Retire pending work while a switch or Add may still leave this visit in place.
    pub(crate) fn invalidate_before_switch(&self, window: &Postroom) {
        if let Some(binding) = self.binding.borrow_mut().as_mut() {
            binding.discard_events();
        }
        if let Some(center) = &self.center {
            let mut session = self.session.borrow_mut();
            session.set_suspended(&**center, true);
            labels(window, &session);
        }
    }

    /// Retire the blocked queue before opening the gate on the same visit.
    pub(crate) fn resume_after(&self, activation: &Activation, unblock: impl FnOnce() -> bool) {
        let serial = {
            let mut binding = self.binding.borrow_mut();
            let session = self.session.borrow();
            binding
                .as_mut()
                .filter(|binding| binding.is_managed_visit(activation))
                .and_then(|binding| session.retire_suspended_queue(&mut binding.events))
        };
        if unblock()
            && let Some(serial) = serial
            && self
                .binding
                .borrow()
                .as_ref()
                .is_some_and(|binding| binding.is_managed_visit(activation))
        {
            self.session.borrow_mut().resume_if_suspended(serial);
        }
    }

    /// Drop the receiver and settings once its visit is retired.
    pub(crate) fn unbind(&self, window: &Postroom) {
        self.binding.take();
        if let Some(center) = &self.center {
            let mut session = self.session.borrow_mut();
            session.reset(&**center);
            labels(window, &session);
        }
    }

    pub fn shutdown(&self) {
        self.timer.stop();
        self.binding.take();
        if let Some(center) = &self.center {
            self.session.borrow_mut().reset(&**center);
        }
    }
}

fn labels(window: &Postroom, session: &Session) {
    let (action, description) = match session.consent {
        Consent::Off => ("Enable alerts", "Off for this sign-in"),
        Consent::Requesting => (
            "Requesting permission…",
            "Check the macOS permission prompt",
        ),
        Consent::Allowed => ("Disable alerts", "On for this sign-in"),
        Consent::Denied => ("Enable alerts", "Check System Settings → Notifications"),
    };
    window.set_notification_action(action.into());
    window.set_notification_status(description.into());
    window.set_notification_pending(session.consent == Consent::Requesting);
    window.set_notification_preview(session.preview);
    window.set_notification_sound(session.sound);
    window.set_notification_bounce(session.bounce);
    window.set_notification_dock(session.dock);
}

fn focused(window: &Postroom, state: &Ui, event: &NotificationEvent, epoch: u64) -> bool {
    if !native_unobscured() {
        return false;
    }
    let state = state.lock().unwrap();
    state.view.epoch == epoch
        && state.view.selection.room.as_deref() == Some(event.room())
        && match event.root() {
            Some(root) => {
                window.get_notification_thread_readable()
                    && state.view.selection.root.as_deref() == Some(root)
            }
            None => window.get_channel_readable(),
        }
}

fn sync(window: &Postroom, binding: &mut Binding, session: &mut Session, center: &Center) {
    let (epoch, membership, posts, suspended) = {
        let legacy_epoch = match &binding.destination {
            Destination::Legacy(_) => binding
                .slot
                .lock()
                .unwrap()
                .as_ref()
                .map(|(_, epoch)| *epoch),
            Destination::Managed(..) => None,
        };
        let owns_visit = binding.owns_visit();
        let state = binding.state.lock().unwrap();
        let epoch = match &binding.destination {
            Destination::Legacy(_) => legacy_epoch,
            Destination::Managed(..) => {
                (owns_visit && state.view.signed_in).then_some(state.view.epoch)
            }
        };
        (
            epoch,
            state.view.membership_revision,
            state.view.post_revision,
            matches!(&binding.destination, Destination::Managed(..))
                && !workspace_available(&state),
        )
    };
    if epoch != session.epoch {
        session.reset(center);
        session.epoch = epoch;
        session.membership = membership;
        session.posts = posts;
        labels(window, session);
    } else if session.membership != membership || (session.preview && session.posts != posts) {
        session.invalidate(center);
        session.membership = membership;
        session.posts = posts;
        if session.consent == Consent::Requesting {
            session.consent = Consent::Off;
            labels(window, session);
        }
    }
    session.posts = posts;
    let consent = session.consent;
    if session.set_suspended(center, suspended) {
        binding.discard_events();
    }
    if session.consent != consent {
        labels(window, session);
    }
}

#[cfg(test)]
pub(crate) fn dispatch_open(
    window: &Postroom,
    state: &Ui,
    slot: &ClientSlot,
    commands: &Sender,
    navigation: &Navigation,
    expected: &(Client, u64),
    post: String,
) {
    if !commands.is_closed()
        && queue_open(state, slot, navigation, expected, post, |command| {
            commands.send(command).is_ok()
        })
    {
        retire_open_surfaces(window);
    }
}

fn queue_open(
    state: &Ui,
    slot: &ClientSlot,
    navigation: &Navigation,
    expected: &(Client, u64),
    post: String,
    send: impl FnOnce(Command) -> bool,
) -> bool {
    open_intent(state, slot, navigation, expected)
        .is_some_and(|intent| send(Command::OpenOriginal(expected.1, intent, post, false)))
}

fn open_intent(
    state: &Ui,
    slot: &ClientSlot,
    navigation: &Navigation,
    (expected, epoch): &(Client, u64),
) -> Option<u64> {
    let view = state.lock().unwrap().view.clone();
    let active = slot.lock().unwrap();
    (view.signed_in
        && view.epoch == *epoch
        && view.server == expected.server()
        && view.account == expected.me().username
        && active.as_ref().is_some_and(|(client, current)| {
            current == epoch
                && client.server() == expected.server()
                && client.me().id == expected.me().id
        }))
    .then(|| next_navigation(navigation))
}

fn retire_open_surfaces(window: &Postroom) {
    // OpenOriginal can await HTTP without publishing a snapshot.
    crate::suspend_search_return(window);
    let preview = window.global::<MediaPreview>();
    if !preview.get_file().is_empty() {
        preview.invoke_close(false);
    }
}

pub fn wire(
    window: &Postroom,
    state: &Ui,
    slot: &ClientSlot,
    commands: &Sender,
    navigation: &Navigation,
    runtime: Handle,
    events: Events,
) -> Alerts {
    let (out, mut responses) = mpsc::unbounded_channel();
    let session = Rc::new(RefCell::new(Session::default()));
    let center = Center::new(out.clone()).map(Rc::new);
    let timer = Timer::default();
    let binding = Rc::new(RefCell::new(None));
    let Some(native) = center else {
        return Alerts {
            timer,
            session,
            center: None,
            binding,
        };
    };
    let center: Rc<AlertsPresenter> = native.clone();
    binding.replace(Some(Binding {
        state: state.clone(),
        slot: slot.clone(),
        navigation: navigation.clone(),
        destination: Destination::Legacy(commands.clone()),
        events,
    }));
    native.clear();
    native.badge(0);
    window.set_supports_notifications(true);
    labels(window, &session.borrow());
    window.on_toggle_notifications({
        let (window, binding, session, native) = (
            window.as_weak(),
            binding.clone(),
            session.clone(),
            native.clone(),
        );
        move || {
            let Some(window) = window.upgrade() else {
                return;
            };
            let mut binding = binding.borrow_mut();
            let Some(binding) = binding.as_mut() else {
                return;
            };
            let mut session = session.borrow_mut();
            sync(&window, binding, &mut session, &native);
            if session.epoch.is_none()
                || session.suspended
                || session.consent == Consent::Requesting
            {
                return;
            }
            if session.consent == Consent::Allowed {
                session.invalidate(&*native);
                session.consent = Consent::Off;
            } else {
                session.invalidate(&*native);
                session.consent = Consent::Requesting;
                native.ask(session.serial);
            }
            labels(&window, &session);
        }
    });
    window.on_change_notification_option({
        let (window, binding, session, native) = (
            window.as_weak(),
            binding.clone(),
            session.clone(),
            native.clone(),
        );
        move |option, value| {
            let Some(window) = window.upgrade() else {
                return;
            };
            let mut binding = binding.borrow_mut();
            let Some(binding) = binding.as_mut() else {
                return;
            };
            let mut session = session.borrow_mut();
            sync(&window, binding, &mut session, &native);
            if session.epoch.is_none()
                || session.suspended
                || session.consent == Consent::Requesting
            {
                return;
            }
            match option.as_str() {
                "preview" => session.set_preview(&*native, value),
                "sound" => session.sound = value,
                "bounce" => session.bounce = value,
                "dock" => session.set_dock(&*native, value),
                _ => return,
            }
            labels(&window, &session);
        }
    });
    let (window, active, current) = (window.as_weak(), binding.clone(), session.clone());
    timer.start(TimerMode::Repeated, Duration::from_millis(120), move || {
        let Some(window) = window.upgrade() else {
            return;
        };
        let mut active = active.borrow_mut();
        let Some(binding) = active.as_mut() else {
            while let Ok(response) = responses.try_recv() {
                if let Response::Shown(_, key, _) | Response::Open(key) = response {
                    native.remove(key);
                }
            }
            return;
        };
        let mut session = current.borrow_mut();
        sync(&window, binding, &mut session, &native);
        let client = binding.slot.lock().unwrap().clone();
        let client = client.filter(|expected| binding.permits(expected, session.scope()));
        session.expire(&*native);
        while let Ok(response) = responses.try_recv() {
            match response {
                Response::Permission(serial, requested, allowed) => {
                    if session.epoch.is_some()
                        && binding.is_current()
                        && session.authorization(serial, requested, allowed)
                    {
                        if allowed {
                            binding.discard_events();
                        } else {
                            session.invalidate(&*native);
                        }
                        labels(&window, &session);
                    }
                }
                Response::Prepared(serial, event, result) if session.accepts(serial) => {
                    session.prepare = None;
                    if let (Some(prepared), Some(expected)) = (result, &client) {
                        let is_focused = focused(&window, &binding.state, &event, expected.1);
                        binding.present_prepared(
                            expected,
                            &mut session,
                            &*native,
                            serial,
                            prepared,
                            is_focused,
                        );
                    }
                }
                Response::Shown(serial, key, success) => {
                    let valid = client
                        .as_ref()
                        .is_some_and(|expected| binding.permits(expected, session.scope()));
                    if session.did_present(&*native, serial, key, success && valid)
                        && session.bounce
                    {
                        native.bounce();
                    }
                }
                Response::Open(key) => {
                    let current = client
                        .as_ref()
                        .is_some_and(|expected| binding.permits(expected, session.scope()));
                    if let Some(post) = session.take_current(&*native, key, current)
                        && let Some(expected) = &client
                    {
                        binding.open(&window, expected, session.scope(), post);
                    }
                }
                Response::Badge(serial, request, badge) => {
                    let valid = client
                        .as_ref()
                        .is_some_and(|expected| binding.permits(expected, session.scope()));
                    session.update_badge(&*native, serial, request, valid.then_some(badge));
                }
                _ => {}
            }
        }

        if session.consent == Consent::Allowed
            && session.inbox.is_none()
            && let Some((client, _)) = &client
            && binding.is_current()
        {
            let mut inbox = NotificationInbox::new(client);
            inbox.set_enabled(true);
            session.inbox = Some(Arc::new(Mutex::new(inbox)));
        }

        let now = Instant::now();
        if session.consent == Consent::Allowed
            && binding.is_current()
            && session.next_permission.is_none_or(|next| next <= now)
        {
            session.next_permission = Some(now + Duration::from_secs(2));
            native.check(session.serial);
        }
        if session.dock
            && binding.is_current()
            && session.badge_job.is_none()
            && session.next_badge.is_none_or(|next| next <= now)
            && let Some((client, _)) = &client
        {
            let (client, out, serial) = (client.clone(), out.clone(), session.serial);
            session.badge_request = session.badge_request.wrapping_add(1);
            let request = session.badge_request;
            session.next_badge = Some(now + Duration::from_secs(8));
            session.badge_job = Some(
                runtime
                    .spawn(async move {
                        let count = client.notification_badge().await.unwrap_or(0);
                        let _ = out.send(Response::Badge(serial, request, count));
                    })
                    .abort_handle(),
            );
        }
        if session.suspended || session.consent != Consent::Allowed {
            binding.discard_events();
        } else if session.prepare.is_none()
            && binding.is_current()
            && let Ok((event_epoch, membership, event)) = binding.events.try_recv()
            && let Some(inbox) = session.inbox.clone()
            && let Some((client, epoch)) = client
            && event_epoch == epoch
            && membership == session.membership
        {
            let (serial, preview, out) = (session.serial, session.preview, out.clone());
            let visible =
                focused(&window, &binding.state, &event, epoch).then(|| event.room().to_owned());
            session.prepare = Some(
                runtime
                    .spawn(async move {
                        let mut inbox = inbox.lock().await;
                        let result = tokio::time::timeout(
                            Duration::from_secs(5),
                            inbox.prepare(&client, &event, visible.as_deref(), preview),
                        )
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .flatten()
                        .and_then(|alert| inbox.take(&client, alert.key).map(|post| (alert, post)));
                        let _ = out.send(Response::Prepared(serial, event, result));
                    })
                    .abort_handle(),
            );
        }
    });
    Alerts {
        timer,
        session,
        center: Some(center),
        binding,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[derive(Default)]
    struct MockCenter {
        delivered: RefCell<Vec<Uuid>>,
        previews: RefCell<Vec<String>>,
        removed: RefCell<Vec<Uuid>>,
        clears: std::cell::Cell<u8>,
    }

    impl Presenter for MockCenter {
        fn deliver(&self, _: u64, alert: PreparedNotification) {
            self.delivered.borrow_mut().push(alert.key);
            if let Some(preview) = alert.preview {
                self.previews.borrow_mut().push(preview);
            }
        }
        fn discard(&self, key: Uuid) {
            self.removed.borrow_mut().push(key);
        }

        fn clear(&self) {
            self.clears.set(self.clears.get() + 1);
        }

        fn badge(&self, _: u64) {}
    }

    pub(crate) struct CheckedPreview {
        scope: Scope,
        view: Arc<crate::controller::Snapshot>,
        session: Session,
    }

    impl CheckedPreview {
        pub(crate) fn hold(
            view: crate::controller::Snapshot,
            slot: ClientSlot,
            client: &Client,
        ) -> Self {
            let epoch = view.epoch;
            let session = Session {
                epoch: Some(epoch),
                membership: view.membership_revision,
                posts: view.post_revision,
                consent: Consent::Allowed,
                preview: true,
                ..Default::default()
            };
            let state = Ui::default();
            state.lock().unwrap().view = Arc::new(view);
            let binding = Binding {
                state,
                slot,
                navigation: Navigation::default(),
                destination: Destination::Legacy(mpsc::unbounded_channel().0),
                events: mpsc::channel(1).1,
            };
            let scope = session.scope().unwrap();
            let view = binding
                .checked_snapshot(&(client.clone(), epoch), scope)
                .unwrap();
            assert_eq!(scope.authorize(&view, || ()), Some(()));
            Self {
                scope,
                view,
                session,
            }
        }

        pub(crate) fn deliver(mut self) -> usize {
            let center = MockCenter::default();
            let serial = self.session.serial;
            let _ = self.scope.authorize(&self.view, || {
                self.session.present(
                    &center,
                    serial,
                    PreparedNotification {
                        key: Uuid::from_u128(1),
                        sound: false,
                        preview: Some("synthetic message".into()),
                    },
                    "same-post-id".into(),
                    false,
                );
            });
            center.delivered.into_inner().len()
        }
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered attachment focus"]
    fn notification_dispatch_clears_ready_draft_preview_without_a_snapshot() {
        use crate::controller::{RoomLine, Snapshot};
        use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
        use mm_client::FileInfo;
        use slint::platform::PointerEventButton;
        use std::sync::atomic::Ordering;
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
            time::timeout,
        };

        assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
        i_slint_backend_testing::init_no_event_loop();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (client, previous_user) = runtime.block_on(async {
            timeout(Duration::from_secs(5), async {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = format!("http://{}/", listener.local_addr().unwrap());
                let fixture = tokio::spawn(async move {
                    for id in ["viewer", "previous"] {
                        let (mut stream, _) = listener.accept().await.unwrap();
                        let mut headers = Vec::new();
                        while !headers.ends_with(b"\r\n\r\n") {
                            headers.push(stream.read_u8().await.unwrap());
                            assert!(headers.len() <= 8192);
                        }
                        assert!(headers.starts_with(b"GET /api/v4/users/me "));
                        let body = format!(r#"{{"id":"{id}","username":"fixture"}}"#);
                        stream.write_all(format!(
                            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()
                        ).as_bytes()).await.unwrap();
                    }
                });
                let client = Client::resume(&addr, "synthetic").await.unwrap();
                let other = Client::resume(&addr, "synthetic-previous").await.unwrap();
                fixture.await.unwrap();
                (client, other)
            }).await.unwrap()
        });

        let ui = Postroom::new().unwrap();
        ui.window().set_size(slint::PhysicalSize::new(640, 700));
        let files = vec![FileInfo {
            id: "image".into(),
            name: "draft.png".into(),
            size: None,
            mime_type: Some("image/png".into()),
        }];
        let mut view = Snapshot {
            signed_in: true,
            epoch: 5,
            account: client.me().username.clone(),
            server: client.server().into(),
            draft_files: files.clone(),
            rooms: vec![RoomLine {
                id: "room".into(),
                name: "Room".into(),
                detail: String::new(),
                unread: 0,
                mentions: 0,
                last_post_at: 0,
                direct: false,
            }],
            ..Snapshot::default()
        };
        view.selection.room(Some("room".into()));
        let state = Ui::default();
        let view = Arc::new(view);
        state.lock().unwrap().view = view.clone();
        let slot = ClientSlot::default();
        *slot.lock().unwrap() = Some((client.clone(), 5));
        let navigation = Navigation::default();
        let (commands, mut receiver) = mpsc::unbounded_channel();
        crate::media::wire_preview(
            &ui,
            runtime.handle().clone(),
            state.clone(),
            slot.clone(),
            navigation.clone(),
            tokio::sync::mpsc::unbounded_channel().0,
        );
        ui.set_signed_in(true);
        ui.set_selected_room("room".into());
        ui.set_draft_files(crate::media::rows(&files));
        ui.show().unwrap();
        mock_elapsed_time(Duration::from_millis(32));
        ElementHandle::find_by_accessible_label(&ui, "Preview image draft.png")
            .find(|item| item.accessible_role() == Some(AccessibleRole::Button))
            .unwrap()
            .mock_single_click(PointerEventButton::Left);
        mock_elapsed_time(Duration::from_millis(32));
        let preview = ui.global::<MediaPreview>();
        assert_eq!(preview.get_draft_source(), "channel");
        assert_eq!(preview.get_file(), "image");
        // The runtime is idle, so this is a ready image without contacting a server.
        preview.set_pixels(slint::Image::from_rgba8(slint::SharedPixelBuffer::new(
            2, 2,
        )));
        preview.set_state("ready".into());
        let search = ui.global::<crate::PostActions>();
        search.set_can_return_to_results(true);
        search.set_checking_return(true);
        let weak = ui.as_weak();
        search.on_reload(move || {
            weak.unwrap()
                .global::<crate::PostActions>()
                .set_checking_return(false);
        });
        for stale in [(client.clone(), 4), (previous_user, 5)] {
            dispatch_open(
                &ui,
                &state,
                &slot,
                &commands,
                &navigation,
                &stale,
                "old".into(),
            );
            assert_eq!(navigation.load(Ordering::Acquire), 0);
            assert_eq!(preview.get_pixels().size().width, 2);
            assert!(search.get_checking_return());
            assert!(!search.get_opening_original());
            assert!(receiver.try_recv().is_err());
        }
        let mut session = Session {
            epoch: Some(5),
            consent: Consent::Allowed,
            ..Default::default()
        };
        let center = MockCenter::default();
        let key = Uuid::new_v4();
        session.present(
            &center,
            0,
            PreparedNotification {
                key,
                sound: false,
                preview: None,
            },
            "notification-target".into(),
            false,
        );
        let target = session.take(&center, key).unwrap();
        dispatch_open(
            &ui,
            &state,
            &slot,
            &commands,
            &navigation,
            &(client, 5),
            target,
        );
        assert!(matches!(
            receiver.try_recv(),
            Ok(Command::OpenOriginal(5, 1, post, false)) if post == "notification-target"
        ));
        assert!(Arc::ptr_eq(&view, &state.lock().unwrap().view));
        assert!(!search.get_checking_return());
        assert!(search.get_opening_original());
        assert!(preview.get_file().is_empty());
        assert_eq!(preview.get_pixels().size().width, 0);
        assert!(preview.get_return_focus().is_empty());
        mock_elapsed_time(Duration::from_millis(32));
        let focused = i_slint_core::window::WindowInner::from_pub(ui.window())
            .focus_item
            .borrow()
            .upgrade();
        assert!(
            focused
                .as_ref()
                .and_then(|item| item.accessible_string_property(
                    i_slint_core::accessibility::AccessibleStringProperty::Label,
                ))
                .is_none_or(|label| label != "Preview image draft.png")
        );
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered notification controls"]
    fn workspace_menu_opens_notification_settings() {
        use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
        use slint::platform::PointerEventButton;

        assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.window().set_size(slint::PhysicalSize::new(1180, 790));
        ui.set_signed_in(true);
        ui.set_supports_notifications(true);
        labels(&ui, &Session::default());
        ui.show().unwrap();

        let button = |label| {
            ElementHandle::find_by_accessible_label(&ui, label)
                .find(|item| item.accessible_role() == Some(AccessibleRole::Button))
                .unwrap_or_else(|| panic!("Missing button {label}"))
        };
        mock_elapsed_time(Duration::from_millis(32));
        button("Workspace menu").mock_single_click(PointerEventButton::Left);
        mock_elapsed_time(Duration::from_millis(32));
        button("Notifications…").mock_single_click(PointerEventButton::Left);
        mock_elapsed_time(Duration::from_millis(32));

        let toggles = Rc::new(RefCell::new(0));
        let called = toggles.clone();
        ui.on_toggle_notifications(move || *called.borrow_mut() += 1);
        button("Enable alerts").mock_single_click(PointerEventButton::Left);
        assert_eq!(*toggles.borrow(), 1);
        button("Done").mock_single_click(PointerEventButton::Left);
        mock_elapsed_time(Duration::from_millis(32));
        assert_eq!(
            ElementHandle::find_by_accessible_label(&ui, "Enable alerts").count(),
            0
        );
    }

    #[test]
    fn mock_center_rejects_denied_and_stale_alerts_and_consumes_click_once() {
        let mut gate = Session {
            epoch: Some(1),
            serial: 7,
            consent: Consent::Requesting,
            ..Default::default()
        };
        let center = MockCenter::default();
        let key = Uuid::new_v4();
        let alert = || PreparedNotification {
            key,
            sound: false,
            preview: None,
        };
        assert!(gate.authorization(7, true, false));
        gate.present(&center, 7, alert(), "post".into(), false);
        assert!(!gate.authorization(7, true, true));
        gate.serial = 8;
        gate.consent = Consent::Requesting;
        assert!(gate.authorization(8, true, true));
        gate.present(&center, 8, alert(), "post".into(), true);
        assert!(center.delivered.borrow().is_empty());
        gate.present(&center, 8, alert(), "post".into(), false);
        assert_eq!(&*center.delivered.borrow(), &[key]);
        assert_eq!(gate.take(&center, key).as_deref(), Some("post"));
        assert!(gate.take(&center, key).is_none());
        gate.present(&center, 8, alert(), "post".into(), false);
        assert!(gate.authorization(8, false, false));
        assert!(gate.take(&center, key).is_none());
        assert!(!gate.did_present(&center, 8, key, true));
        assert_eq!(center.removed.borrow().len(), 4);
    }

    #[test]
    fn prepared_notification_cannot_present_after_visit_expiry() {
        use crate::controller::Snapshot;
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
            time::timeout,
        };

        async fn fixture_client() -> Client {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let server = format!("http://{}/", listener.local_addr().unwrap());
            let respond = async {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    head.push(socket.read_u8().await.unwrap());
                    assert!(head.len() <= 8192);
                }
                assert!(head.starts_with(b"GET /api/v4/users/me "));
                let body = r#"{"id":"same-user","username":"fixture"}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            };
            let (client, ()) = tokio::join!(Client::resume(&server, "synthetic"), respond);
            client.unwrap()
        }

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (a, b) = runtime.block_on(async {
            timeout(Duration::from_secs(5), async {
                tokio::join!(fixture_client(), fixture_client())
            })
            .await
            .unwrap()
        });
        assert_ne!(a.server(), b.server());
        let center = MockCenter::default();
        let binding = Binding {
            state: Ui::default(),
            slot: ClientSlot::default(),
            navigation: Navigation::default(),
            destination: Destination::Legacy(mpsc::unbounded_channel().0),
            events: mpsc::channel(1).1,
        };
        let mut session = Session::default();
        let enter = |session: &mut Session, client: &Client| {
            session.reset(&center);
            let epoch = 5;
            binding.state.lock().unwrap().view = Arc::new(Snapshot {
                signed_in: true,
                epoch,
                server: client.server().into(),
                account: client.me().username.clone(),
                notification_access: Some(AccessRevision::default()),
                ..Default::default()
            });
            let expected = (client.clone(), epoch);
            *binding.slot.lock().unwrap() = Some(expected.clone());
            session.epoch = Some(epoch);
            session.consent = Consent::Requesting;
            assert!(session.authorization(session.serial, true, true));
            expected
        };
        let deliver = |session: &mut Session, expected: &(Client, u64), serial, id| {
            binding.present_prepared(
                expected,
                session,
                &center,
                serial,
                (
                    PreparedNotification {
                        key: Uuid::from_u128(id),
                        sound: false,
                        preview: None,
                    },
                    "same-post-id".into(),
                ),
                false,
            );
        };

        let a1 = enter(&mut session, &a);
        let a1_serial = session.serial;
        deliver(&mut session, &a1, a1_serial, 1);
        let b_visit = enter(&mut session, &b);
        let b_serial = session.serial;
        deliver(&mut session, &b_visit, a1_serial, 2);
        deliver(&mut session, &b_visit, b_serial, 3);
        let a2 = enter(&mut session, &a);
        let a2_serial = session.serial;
        deliver(&mut session, &a2, a1_serial, 4);
        deliver(&mut session, &a2, a2_serial, 5);

        // Expiry clears the client slot before a replacement snapshot reaches the UI.
        assert!(binding.slot.lock().unwrap().take().is_some());
        assert!(session.accepts(a2_serial));
        deliver(&mut session, &a2, a2_serial, 6);
        assert_eq!(
            &*center.delivered.borrow(),
            &[Uuid::from_u128(1), Uuid::from_u128(3), Uuid::from_u128(5)]
        );
    }

    #[test]
    fn notification_click_requires_the_originating_foreground_visit() {
        use crate::account_runtime::{AccountKey, AccountRuntime, Activation, WorkerId};

        let mut runtime = AccountRuntime::<u8, ()>::default();
        let account = |server| AccountKey::new(server, "same-user-id");
        let a = runtime
            .reserve(account("https://a.example.invalid/"), 1)
            .unwrap();
        let b = runtime
            .reserve(account("https://b.example.invalid/"), 1)
            .unwrap();
        runtime.install(&a, ()).unwrap();
        runtime.install(&b, ()).unwrap();
        let activate = |runtime: &mut AccountRuntime<u8, ()>, worker: &WorkerId| {
            let visit = runtime.prepare_activation(worker).unwrap();
            assert_eq!(
                runtime.commit_activation(&visit, || Ok::<_, ()>(Some(()))),
                Ok(Some(()))
            );
            visit
        };
        let center = MockCenter::default();
        let present = |session: &mut Session, serial, key| {
            session.present(
                &center,
                serial,
                PreparedNotification {
                    key,
                    sound: false,
                    preview: None,
                },
                "same-post-id".into(),
                false,
            );
        };
        let click =
            |runtime: &AccountRuntime<u8, ()>, visit: &Activation, session: &mut Session, key| {
                session.take_current(&center, key, runtime.foreground(visit).is_some())
            };

        let a1 = activate(&mut runtime, &a);
        let mut alerts = Session {
            epoch: Some(5),
            consent: Consent::Requesting,
            ..Default::default()
        };
        let a_serial = alerts.serial;
        assert!(alerts.authorization(a_serial, true, true));
        let old_a = Uuid::from_u128(1);
        present(&mut alerts, a_serial, old_a);
        alerts.dock = true;
        alerts.update_badge(&center, a_serial, 0, Some(7));
        assert_eq!(alerts.badge, 7);

        alerts.reset(&center);
        let b_visit = activate(&mut runtime, &b);
        alerts.epoch = Some(5);
        assert_eq!(alerts.consent, Consent::Off);
        assert!(!alerts.dock);
        assert_eq!(alerts.badge, 0);
        alerts.consent = Consent::Requesting;
        assert!(!alerts.authorization(a_serial, true, true));
        assert_eq!(alerts.consent, Consent::Requesting);
        let b_serial = alerts.serial;
        assert!(alerts.authorization(b_serial, true, true));
        alerts.dock = true;
        alerts.update_badge(&center, a_serial, 0, Some(9));
        assert_eq!(alerts.badge, 0);
        alerts.update_badge(&center, b_serial, 0, Some(2));
        assert_eq!(alerts.badge, 2);

        let b_key = Uuid::from_u128(2);
        present(&mut alerts, b_serial, b_key);
        assert!(!alerts.did_present(&center, a_serial, old_a, true));
        assert!(click(&runtime, &a1, &mut alerts, b_key).is_none());
        assert!(click(&runtime, &b_visit, &mut alerts, old_a).is_none());
        assert_eq!(
            click(&runtime, &b_visit, &mut alerts, b_key).as_deref(),
            Some("same-post-id")
        );
        assert!(click(&runtime, &b_visit, &mut alerts, b_key).is_none());

        alerts.reset(&center);
        let a2 = activate(&mut runtime, &a);
        assert_eq!(a1.worker_id(), a2.worker_id());
        assert_ne!(a1, a2);
        assert_eq!(alerts.consent, Consent::Off);
        alerts.epoch = Some(5);
        alerts.consent = Consent::Requesting;
        let fresh_serial = alerts.serial;
        assert!(!alerts.authorization(b_serial, true, true));
        assert!(alerts.authorization(fresh_serial, true, true));
        let a_key = Uuid::from_u128(3);
        present(&mut alerts, a_serial, old_a);
        present(&mut alerts, fresh_serial, a_key);
        assert_eq!(&*center.delivered.borrow(), &[old_a, b_key, a_key]);
        assert!(click(&runtime, &a1, &mut alerts, a_key).is_none());
        assert!(click(&runtime, &a2, &mut alerts, old_a).is_none());
        assert!(click(&runtime, &a2, &mut alerts, b_key).is_none());
        assert_eq!(
            click(&runtime, &a2, &mut alerts, a_key).as_deref(),
            Some("same-post-id")
        );
        assert!(click(&runtime, &a2, &mut alerts, a_key).is_none());
        assert_eq!(center.clears.get(), 2);
    }

    #[test]
    fn notification_scope_rejects_revocation_before_show_and_click() {
        let center = MockCenter::default();
        let mut session = Session {
            epoch: Some(5),
            membership: 7,
            consent: Consent::Allowed,
            ..Default::default()
        };
        let mut view = crate::controller::Snapshot {
            epoch: 5,
            membership_revision: 7,
            signed_in: true,
            ..Default::default()
        };
        let captured = session.scope().unwrap();
        let serial = session.serial;
        let alert = |id| PreparedNotification {
            key: Uuid::from_u128(id),
            sound: false,
            preview: None,
        };
        session.present(&center, serial, alert(1), "first".into(), false);
        assert!(captured.matches(&view));

        view.membership_revision += 1;
        session.present(
            &center,
            serial,
            alert(2),
            "late".into(),
            !captured.matches(&view),
        );
        assert_eq!(&*center.delivered.borrow(), &[Uuid::from_u128(1)]);
        assert!(
            session
                .take_current(&center, Uuid::from_u128(1), captured.matches(&view))
                .is_none()
        );

        session.invalidate(&center);
        session.membership = view.membership_revision;
        let fresh = session.scope().unwrap();
        let serial = session.serial;
        session.present(
            &center,
            serial,
            alert(3),
            "fresh".into(),
            !fresh.matches(&view),
        );
        assert_eq!(
            session
                .take_current(&center, Uuid::from_u128(3), fresh.matches(&view))
                .as_deref(),
            Some("fresh")
        );
        view.epoch += 1;
        assert!(!fresh.matches(&view));
    }

    #[test]
    fn notification_settings_and_refused_switch_retire_pending_work() {
        let center = MockCenter::default();
        let mut state = crate::UiState::default();
        let mut session = Session {
            epoch: Some(5),
            consent: Consent::Allowed,
            preview: true,
            posts: 4,
            ..Default::default()
        };
        assert!(workspace_available(&state));
        state.adding_account.store(true, Ordering::Release);
        assert!(!workspace_available(&state));
        state.adding_account.store(false, Ordering::Release);
        state.switching_account = true;
        assert!(!workspace_available(&state));

        let scope = session.scope().unwrap();
        let changed_post = crate::controller::Snapshot {
            epoch: 5,
            signed_in: true,
            post_revision: 5,
            ..Default::default()
        };
        assert!(!scope.matches(&changed_post));
        let preview_serial = session.serial;
        session.set_preview(&center, false);
        assert!(!session.accepts(preview_serial));
        assert!(session.scope().unwrap().matches(&changed_post));
        session.set_dock(&center, true);
        let serial = session.serial;
        let request = session.badge_request;
        session.set_dock(&center, false);
        session.set_dock(&center, true);
        session.update_badge(&center, serial, request, Some(99));
        assert_eq!(session.badge, 0);
        session.update_badge(&center, serial, session.badge_request, Some(2));
        assert_eq!(session.badge, 2);

        session.set_suspended(&center, true);
        state.switching_account = false;
        assert!(workspace_available(&state));
        assert!(session.set_suspended(&center, false));
        assert_eq!(session.consent, Consent::Allowed);
        assert!(!session.accepts(serial));
        assert_eq!(session.badge, 0);
        assert_eq!(center.clears.get(), 2);
    }

    #[test]
    fn live_revocation_blocks_show_and_click_before_snapshot_delivery() {
        let center = MockCenter::default();
        let revoked = AccessRevision::default();
        let neighbor = AccessRevision::default();
        revoked.set(7);
        neighbor.set(7);
        let frame = |access| crate::controller::Snapshot {
            epoch: 5,
            membership_revision: 7,
            signed_in: true,
            notification_access: Some(access),
            ..Default::default()
        };
        let old_frame = frame(revoked.clone());
        let neighbor_frame = frame(neighbor);
        let mut session = Session {
            epoch: Some(5),
            membership: 7,
            consent: Consent::Allowed,
            ..Default::default()
        };
        let scope = session.scope().unwrap();
        let serial = session.serial;
        let alert = |id| PreparedNotification {
            key: Uuid::from_u128(id),
            sound: false,
            preview: None,
        };

        assert_eq!(
            scope.authorize(&old_frame, || {
                session.present(&center, serial, alert(1), "already visible".into(), false);
            }),
            Some(())
        );
        revoked.set(8);
        assert!(scope.matches(&old_frame));
        assert!(
            scope
                .authorize(&old_frame, || {
                    session.present(&center, serial, alert(2), "late preparation".into(), false);
                })
                .is_none()
        );
        assert!(
            scope
                .authorize(&old_frame, || session.take(&center, Uuid::from_u128(1)))
                .is_none()
        );
        assert_eq!(&*center.delivered.borrow(), &[Uuid::from_u128(1)]);

        let mut neighbor_session = Session {
            epoch: Some(5),
            membership: 7,
            consent: Consent::Allowed,
            ..Default::default()
        };
        let neighbor_scope = neighbor_session.scope().unwrap();
        assert_eq!(
            neighbor_scope
                .authorize(&neighbor_frame, || {
                    neighbor_session.present(&center, 0, alert(3), "unaffected".into(), false);
                    neighbor_session.take(&center, Uuid::from_u128(3))
                })
                .flatten()
                .as_deref(),
            Some("unaffected")
        );
        let updated_frame = crate::controller::Snapshot {
            membership_revision: 8,
            ..old_frame
        };
        session.invalidate(&center);
        session.membership = 8;
        let fresh = session.scope().unwrap();
        assert_eq!(fresh.authorize(&updated_frame, || ()), Some(()));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn alerts_keeps_receiver_on_refused_add_and_closes_it_on_shutdown() {
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        let (sender, events) = mpsc::channel(2);
        let state = Ui::default();
        let center = Rc::new(Center);
        let binding = |events| Binding {
            state: state.clone(),
            slot: ClientSlot::default(),
            navigation: Navigation::default(),
            destination: Destination::Legacy(mpsc::unbounded_channel().0),
            events,
        };
        let alerts = Alerts {
            timer: Timer::default(),
            session: Rc::new(RefCell::new(Session {
                epoch: Some(5),
                consent: Consent::Allowed,
                preview: true,
                dock: true,
                ..Default::default()
            })),
            center: Some(center.clone()),
            binding: Rc::new(RefCell::new(Some(binding(events)))),
        };

        let old_key = Uuid::from_u128(1);
        let old_serial = {
            let mut session = alerts.session.borrow_mut();
            let serial = session.serial;
            session.present(
                &*center,
                serial,
                PreparedNotification {
                    key: old_key,
                    sound: false,
                    preview: Some("synthetic preview".into()),
                },
                "post".into(),
                false,
            );
            assert_eq!(session.routes.len(), 1);
            serial
        };

        {
            let mut state = state.lock().unwrap();
            state.adding_account.store(true, Ordering::Release);
            state.switching_account = true;
        }
        alerts.invalidate_before_switch(&ui);
        {
            let mut session = alerts.session.borrow_mut();
            assert!(session.suspended);
            assert_eq!(session.consent, Consent::Allowed);
            assert!(session.preview && session.dock);
            assert!(session.take(&*center, old_key).is_none());
            assert!(!session.authorization(old_serial, true, true));
        }

        // A refusal before retirement keeps the exact receiver in Alerts.
        {
            let mut state = state.lock().unwrap();
            state.switching_account = false;
            state.adding_account.store(false, Ordering::Release);
        }
        assert!(sender.try_reserve().is_ok());
        assert_eq!(
            alerts.binding.borrow().as_ref().unwrap().events.capacity(),
            2
        );

        alerts.unbind(&ui);
        assert!(sender.is_closed());
        assert_eq!(alerts.session.borrow().consent, Consent::Off);

        let (next_sender, next_receiver) = mpsc::channel(2);
        alerts.binding.replace(Some(binding(next_receiver)));
        alerts.shutdown();
        assert!(next_sender.is_closed());
        assert!(alerts.binding.borrow().is_none());
        assert!(alerts.session.borrow().routes.is_empty());
    }

    #[test]
    fn fresh_alert_is_delivered_after_refusal_in_the_same_visit() {
        let center = MockCenter::default();
        for adding in [false, true] {
            let mut view = crate::UiState::default();
            let mut session = Session {
                epoch: Some(5),
                consent: Consent::Allowed,
                preview: true,
                sound: true,
                bounce: true,
                dock: true,
                ..Default::default()
            };
            let prepared = |id| PreparedNotification {
                key: Uuid::from_u128(id),
                sound: true,
                preview: Some("synthetic DM".into()),
            };
            let first = 10 + if adding { 10 } else { 0 };
            let original_serial = session.serial;
            session.present(
                &center,
                original_serial,
                prepared(first),
                "old".into(),
                false,
            );

            view.switching_account = !adding;
            view.adding_account.store(adding, Ordering::Release);
            assert!(session.set_suspended(&center, !workspace_available(&view)));
            let suspended_serial = session.serial;
            session.present(
                &center,
                suspended_serial,
                prepared(first + 1),
                "busy".into(),
                false,
            );
            assert!(session.take(&center, Uuid::from_u128(first)).is_none());
            assert!(!session.authorization(original_serial, false, false));

            view.switching_account = false;
            view.adding_account.store(false, Ordering::Release);
            assert!(session.set_suspended(&center, !workspace_available(&view)));
            assert_eq!(session.consent, Consent::Allowed);
            assert!(session.preview && session.sound && session.bounce && session.dock);
            session.present(
                &center,
                original_serial,
                prepared(first + 2),
                "late".into(),
                false,
            );
            session.present(
                &center,
                suspended_serial,
                prepared(first + 3),
                "fresh".into(),
                false,
            );
            assert_eq!(
                &*center.delivered.borrow(),
                &[Uuid::from_u128(first), Uuid::from_u128(first + 3)]
            );
            assert_eq!(
                session.take(&center, Uuid::from_u128(first + 3)).as_deref(),
                Some("fresh")
            );

            // Retiring the actual visit erases the grant, even if its worker returns.
            session.reset(&center);
            assert_eq!(session.consent, Consent::Off);
            assert!(!session.preview && !session.sound && !session.bounce && !session.dock);
            center.delivered.borrow_mut().clear();
        }
    }

    #[test]
    fn revoked_delayed_preview_stays_hidden_after_switch_refusal() {
        let center = Rc::new(MockCenter::default());
        let alerts = Alerts::for_test(center.clone());
        let access = AccessRevision::default();
        access.set(7);
        let mut frame = crate::controller::Snapshot {
            epoch: 5,
            membership_revision: 7,
            signed_in: true,
            notification_access: Some(access.clone()),
            ..Default::default()
        };
        let mut session = alerts.session.borrow_mut();
        session.epoch = Some(frame.epoch);
        session.membership = frame.membership_revision;
        session.consent = Consent::Allowed;
        session.preview = true;
        let old_scope = session.scope().unwrap();
        let old_serial = session.serial;
        let delayed = PreparedNotification {
            key: Uuid::from_u128(1),
            sound: false,
            preview: Some("revoked DM".into()),
        };

        // Hold the completion while Switch is pending. The controller applies
        // revocation before the old workspace receives a new snapshot.
        session.set_suspended(&*center, true);
        access.set(8);
        assert!(session.scope().is_none());
        session.set_suspended(&*center, false);
        assert_eq!(session.consent, Consent::Allowed);
        assert!(session.preview && old_scope.matches(&frame));
        assert!(
            old_scope
                .authorize(&frame, || {
                    session.present(&*center, old_serial, delayed, "revoked".into(), false);
                })
                .is_none()
        );
        assert!(center.delivered.borrow().is_empty());
        assert!(center.previews.borrow().is_empty());

        // The same authorized visit can publish a different post after the
        // new access revision is installed.
        frame.membership_revision = 8;
        session.invalidate(&*center);
        session.membership = frame.membership_revision;
        let current_serial = session.serial;
        let scope = session.scope().unwrap();
        let fresh_key = Uuid::from_u128(2);
        assert_eq!(
            scope.authorize(&frame, || {
                session.present(
                    &*center,
                    current_serial,
                    PreparedNotification {
                        key: fresh_key,
                        sound: false,
                        preview: Some("allowed DM".into()),
                    },
                    "allowed".into(),
                    false,
                );
            }),
            Some(())
        );
        assert_eq!(&*center.delivered.borrow(), &[fresh_key]);
        assert_eq!(&*center.previews.borrow(), &["allowed DM"]);
    }

    #[test]
    fn dm_queued_after_cancel_add_survives_the_first_tick() {
        assert_dm_survives_resume(true);
    }

    #[test]
    fn dm_queued_after_switch_refusal_survives_the_first_tick() {
        assert_dm_survives_resume(false);
    }

    fn assert_dm_survives_resume(adding: bool) {
        let center = MockCenter::default();
        let mut state = crate::UiState::default();
        let mut session = Session {
            epoch: Some(5),
            consent: Consent::Allowed,
            ..Default::default()
        };
        let (sender, mut events) = mpsc::channel(2);
        state.switching_account = !adding;
        state.adding_account.store(adding, Ordering::Release);
        assert!(session.set_suspended(&center, !workspace_available(&state)));
        sender
            .try_send(("during hold", Uuid::from_u128(1)))
            .unwrap();

        let serial = session.retire_suspended_queue(&mut events).unwrap();
        state.switching_account = false;
        state.adding_account.store(false, Ordering::Release);
        // The sender can run as soon as the gate opens, before any UI poll.
        let fresh_key = Uuid::from_u128(2);
        sender.try_send(("fresh DM", fresh_key)).unwrap();
        session.resume_if_suspended(serial);

        if session.set_suspended(&center, !workspace_available(&state)) {
            discard_queued(&mut events);
        }
        while let Ok((post, key)) = events.try_recv() {
            session.present(
                &center,
                serial,
                PreparedNotification {
                    key,
                    sound: false,
                    preview: None,
                },
                post.into(),
                false,
            );
        }
        assert_eq!(&*center.delivered.borrow(), &[fresh_key]);
        assert_eq!(
            session.take(&center, fresh_key).as_deref(),
            Some("fresh DM")
        );
        assert!(session.take(&center, fresh_key).is_none());
    }

    #[test]
    fn dm_queued_during_mfa_cancel_callback_survives_the_first_tick() {
        use crate::account_runtime::{AccountKey, AccountRuntime};

        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        let mut accounts = AccountRuntime::<(), ()>::default();
        let worker = accounts
            .reserve(AccountKey::new("https://a.example.invalid/", "user"), ())
            .unwrap();
        let activation = accounts.prepare_activation(&worker).unwrap();
        let center = MockCenter::default();
        let mut session = Session {
            epoch: Some(5),
            consent: Consent::Allowed,
            ..Default::default()
        };
        session.set_suspended(&center, true);
        let (sender, events) = mpsc::channel(2);
        sender.try_send(("during MFA", Uuid::from_u128(1))).unwrap();
        let queue = Rc::new(RefCell::new((session, events)));
        let pending = queue.clone();
        let source = activation.clone();
        let fresh_key = Uuid::from_u128(2);
        let gate = crate::login_form::wire_add_mfa_cancel_for_test(
            &ui,
            activation,
            move |visit, release| {
                assert_eq!(visit, &source);
                let mut queued = pending.borrow_mut();
                let (session, events) = &mut *queued;
                let serial = session.retire_suspended_queue(events).unwrap();
                release();
                sender.try_send(("fresh DM", fresh_key)).unwrap();
                session.resume_if_suspended(serial);
            },
        );

        assert!(gate.load(Ordering::Acquire));
        assert!(ui.get_account_add_mfa_required());
        ui.invoke_cancel_verification();
        assert!(!gate.load(Ordering::Acquire));
        assert!(!ui.get_account_add_mfa_required());

        let mut queued = queue.borrow_mut();
        let (session, events) = &mut *queued;
        if session.set_suspended(&center, gate.load(Ordering::Acquire)) {
            discard_queued(events);
        }
        while let Ok((post, key)) = events.try_recv() {
            session.present(
                &center,
                session.serial,
                PreparedNotification {
                    key,
                    sound: false,
                    preview: None,
                },
                post.into(),
                false,
            );
        }
        assert_eq!(&*center.delivered.borrow(), &[fresh_key]);
        assert_eq!(
            session.take(&center, fresh_key).as_deref(),
            Some("fresh DM")
        );
    }

    #[tokio::test]
    async fn dm_queued_after_confirmed_submitted_add_cancel_survives_the_first_tick() {
        use crate::account_runtime::{AccountKey, AccountRuntime};

        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        let mut accounts = AccountRuntime::<(), ()>::default();
        let worker = accounts
            .reserve(AccountKey::new("https://a.example.invalid/", "user"), ())
            .unwrap();
        accounts.install(&worker, ()).unwrap();
        let activation = accounts.prepare_activation(&worker).unwrap();
        accounts
            .commit_activation(&activation, || Ok::<_, ()>(Some(())))
            .unwrap();
        let (dispatch, _receipts, _task) =
            account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                ForegroundPorts::default()
            });

        let center = MockCenter::default();
        let mut session = Session {
            epoch: Some(5),
            consent: Consent::Allowed,
            ..Default::default()
        };
        session.set_suspended(&center, true);
        let (sender, events) = mpsc::channel(2);
        let during_cancel = sender.clone();
        let queue = Rc::new(RefCell::new((session, events)));
        let pending = queue.clone();
        let source = activation.clone();
        let fresh_key = Uuid::from_u128(2);
        let (gate, confirm) = crate::login_form::cancel_submitted_add_for_test(
            &ui,
            activation.clone(),
            &dispatch,
            move |visit, release| {
                assert_eq!(visit, &source);
                let mut queued = pending.borrow_mut();
                let (session, events) = &mut *queued;
                let serial = session.retire_suspended_queue(events).unwrap();
                release();
                sender.try_send(("fresh DM", fresh_key)).unwrap();
                session.resume_if_suspended(serial);
            },
        );

        // Cancellation is requested but not yet acknowledged.
        assert!(gate.load(Ordering::Acquire));
        during_cancel
            .try_send(("during cancellation", Uuid::from_u128(1)))
            .unwrap();
        confirm(&ui);
        assert!(!gate.load(Ordering::Acquire));
        assert_eq!(accounts.activation_for(&worker), Some(&activation));

        let mut queued = queue.borrow_mut();
        let (session, events) = &mut *queued;
        if session.set_suspended(&center, gate.load(Ordering::Acquire)) {
            discard_queued(events);
        }
        let (post, key) = events.try_recv().unwrap();
        session.present(
            &center,
            session.serial,
            PreparedNotification {
                key,
                sound: false,
                preview: None,
            },
            post.into(),
            false,
        );
        assert!(events.try_recv().is_err());
        assert_eq!(&*center.delivered.borrow(), &[fresh_key]);
        assert_eq!(
            session.take(&center, fresh_key).as_deref(),
            Some("fresh DM")
        );
        assert!(session.take(&center, fresh_key).is_none());
    }
}
