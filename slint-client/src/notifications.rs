use std::{
    cell::RefCell,
    collections::VecDeque,
    rc::Rc,
    sync::Arc,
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
    ClientSlot, Command, MediaPreview, Navigation, Postroom, Sender, Ui, native_unobscured,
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

trait Presenter {
    fn deliver(&self, serial: u64, alert: PreparedNotification);
    fn discard(&self, key: Uuid);
}

impl Presenter for Center {
    fn deliver(&self, serial: u64, alert: PreparedNotification) {
        self.show(serial, alert);
    }
    fn discard(&self, key: Uuid) {
        self.remove(key);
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
    Badge(u64, u64),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Consent {
    #[default]
    Off,
    Requesting,
    Allowed,
    Denied,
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
    badge: u64,
}

impl Session {
    fn accepts(&self, serial: u64) -> bool {
        self.serial == serial && self.consent == Consent::Allowed
    }

    fn authorization(&mut self, serial: u64, requested: bool, allowed: bool) -> bool {
        if self.serial != serial {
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
        if self.consent != Consent::Allowed {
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

    fn invalidate(&mut self, center: &Center) {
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

pub struct Alerts {
    timer: Timer,
    session: Rc<RefCell<Session>>,
    center: Option<Rc<Center>>,
}

impl Alerts {
    pub fn shutdown(&self) {
        self.timer.stop();
        if let Some(center) = &self.center {
            self.session.borrow_mut().invalidate(center);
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

fn sync(window: &Postroom, state: &Ui, slot: &ClientSlot, session: &mut Session, center: &Center) {
    let epoch = slot.lock().unwrap().as_ref().map(|(_, epoch)| *epoch);
    let (membership, posts) = {
        let state = state.lock().unwrap();
        (state.view.membership_revision, state.view.post_revision)
    };
    if epoch != session.epoch {
        session.invalidate(center);
        let serial = session.serial;
        *session = Session {
            epoch,
            membership,
            posts,
            serial,
            ..Default::default()
        };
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
}

pub(crate) fn dispatch_open(
    window: &Postroom,
    state: &Ui,
    slot: &ClientSlot,
    commands: &Sender,
    navigation: &Navigation,
    (expected, epoch): &(Client, u64),
    post: String,
) {
    let view = state.lock().unwrap().view.clone();
    let intent = {
        let active = slot.lock().unwrap();
        if !view.signed_in
            || view.epoch != *epoch
            || view.server != expected.server()
            || view.account != expected.me().username
            || !active.as_ref().is_some_and(|(client, current)| {
                current == epoch
                    && client.server() == expected.server()
                    && client.me().id == expected.me().id
            })
            || commands.is_closed()
        {
            return;
        }
        next_navigation(navigation)
    };
    // OpenOriginal can await HTTP without publishing a snapshot. Retire
    // the preview and its request before dispatching to the controller.
    crate::suspend_search_return(window);
    let preview = window.global::<MediaPreview>();
    if !preview.get_file().is_empty() {
        preview.invoke_close(false);
    }
    let _ = commands.send(Command::OpenOriginal(*epoch, intent, post, false));
}

pub fn wire(
    window: &Postroom,
    state: &Ui,
    slot: &ClientSlot,
    commands: &Sender,
    navigation: &Navigation,
    runtime: Handle,
    mut events: mpsc::Receiver<(u64, u64, NotificationEvent)>,
) -> Alerts {
    let (out, mut responses) = mpsc::unbounded_channel();
    let session = Rc::new(RefCell::new(Session::default()));
    let center = Center::new(out.clone()).map(Rc::new);
    let timer = Timer::default();
    let Some(native) = center.clone() else {
        return Alerts {
            timer,
            session,
            center,
        };
    };
    native.clear();
    native.badge(0);
    window.set_supports_notifications(true);
    labels(window, &session.borrow());
    window.on_toggle_notifications({
        let (window, state, slot, session, native) = (
            window.as_weak(),
            state.clone(),
            slot.clone(),
            session.clone(),
            native.clone(),
        );
        move || {
            let Some(window) = window.upgrade() else {
                return;
            };
            let mut session = session.borrow_mut();
            sync(&window, &state, &slot, &mut session, &native);
            if session.epoch.is_none() || session.consent == Consent::Requesting {
                return;
            }
            if session.consent == Consent::Allowed {
                session.invalidate(&native);
                session.consent = Consent::Off;
            } else {
                session.invalidate(&native);
                session.consent = Consent::Requesting;
                native.ask(session.serial);
            }
            labels(&window, &session);
        }
    });
    window.on_change_notification_option({
        let (window, state, slot, session, native) = (
            window.as_weak(),
            state.clone(),
            slot.clone(),
            session.clone(),
            native.clone(),
        );
        move |option, value| {
            let Some(window) = window.upgrade() else {
                return;
            };
            let mut session = session.borrow_mut();
            sync(&window, &state, &slot, &mut session, &native);
            if session.epoch.is_none() || session.consent == Consent::Requesting {
                return;
            }
            match option.as_str() {
                "preview" => {
                    session.preview = value;
                    // Revoke all routes and remove old OS copies immediately.
                    session.invalidate(&native);
                }
                "sound" => session.sound = value,
                "bounce" => session.bounce = value,
                "dock" => {
                    session.dock = value;
                    session.next_badge = None;
                    if !value {
                        session.badge = 0;
                        native.badge(0);
                    }
                }
                _ => return,
            }
            labels(&window, &session);
        }
    });
    let (window, state, slot, commands, navigation, current) = (
        window.as_weak(),
        state.clone(),
        slot.clone(),
        commands.clone(),
        navigation.clone(),
        session.clone(),
    );
    timer.start(TimerMode::Repeated, Duration::from_millis(120), move || {
        let Some(window) = window.upgrade() else {
            return;
        };
        let mut session = current.borrow_mut();
        sync(&window, &state, &slot, &mut session, &native);
        let client = slot
            .lock()
            .unwrap()
            .clone()
            .filter(|(_, epoch)| Some(*epoch) == session.epoch);
        session.expire(&*native);
        while let Ok(response) = responses.try_recv() {
            match response {
                Response::Permission(serial, requested, allowed) => {
                    if session.authorization(serial, requested, allowed) {
                        if allowed && let Some((client, _)) = &client {
                            if session.inbox.is_none() {
                                let mut inbox = NotificationInbox::new(client);
                                inbox.set_enabled(true);
                                session.inbox = Some(Arc::new(Mutex::new(inbox)));
                            }
                            while events.try_recv().is_ok() {}
                        } else {
                            session.invalidate(&native);
                        }
                        labels(&window, &session);
                    }
                }
                Response::Prepared(serial, event, result) if session.accepts(serial) => {
                    session.prepare = None;
                    if let (Some((mut alert, post)), Some((_, epoch))) = (result, &client) {
                        alert.sound &= session.sound;
                        session.present(
                            &*native,
                            serial,
                            alert,
                            post,
                            focused(&window, &state, &event, *epoch),
                        );
                    }
                }
                Response::Shown(serial, key, success) => {
                    if session.did_present(&*native, serial, key, success) && session.bounce {
                        native.bounce();
                    }
                }
                Response::Open(key) => {
                    if let Some(post) = session.take(&*native, key)
                        && let Some(expected) = &client
                    {
                        dispatch_open(
                            &window,
                            &state,
                            &slot,
                            &commands,
                            &navigation,
                            expected,
                            post,
                        );
                    }
                }
                Response::Badge(serial, badge) if session.serial == serial => {
                    session.badge_job = None;
                    if session.dock && badge != session.badge {
                        native.badge(badge);
                        session.badge = badge;
                    }
                }
                _ => {}
            }
        }

        let now = Instant::now();
        if session.consent == Consent::Allowed
            && session.next_permission.is_none_or(|next| next <= now)
        {
            session.next_permission = Some(now + Duration::from_secs(2));
            native.check(session.serial);
        }
        if session.dock
            && session.badge_job.is_none()
            && session.next_badge.is_none_or(|next| next <= now)
            && let Some((client, _)) = &client
        {
            let (client, out, serial) = (client.clone(), out.clone(), session.serial);
            session.next_badge = Some(now + Duration::from_secs(8));
            session.badge_job = Some(
                runtime
                    .spawn(async move {
                        let count = client.notification_badge().await.unwrap_or(0);
                        let _ = out.send(Response::Badge(serial, count));
                    })
                    .abort_handle(),
            );
        }
        if session.consent != Consent::Allowed {
            while events.try_recv().is_ok() {}
        } else if session.prepare.is_none()
            && let Ok((event_epoch, membership, event)) = events.try_recv()
            && let Some(inbox) = session.inbox.clone()
            && let Some((client, epoch)) = client
            && event_epoch == epoch
            && membership == session.membership
        {
            let (serial, preview, out) = (session.serial, session.preview, out.clone());
            let visible = focused(&window, &state, &event, epoch).then(|| event.room().to_owned());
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
        center,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct MockCenter {
        delivered: RefCell<Vec<Uuid>>,
        removed: RefCell<Vec<Uuid>>,
    }

    impl Presenter for MockCenter {
        fn deliver(&self, _: u64, alert: PreparedNotification) {
            self.delivered.borrow_mut().push(alert.key);
        }
        fn discard(&self, key: Uuid) {
            self.removed.borrow_mut().push(key);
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
}
