use std::{cell::RefCell, rc::Rc, sync::Arc, time::Duration};

use mm_client::{DirectPostEvent, NotificationInbox};
use slint::{ComponentHandle, Timer, TimerMode};
use tokio::{
    runtime::Handle,
    sync::{Mutex, mpsc},
    task::AbortHandle,
};
use uuid::Uuid;

use crate::{
    ClientSlot, Command, Navigation, Postroom, Sender, Ui, native_unobscured, next_navigation,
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
    fn show(&self, _: u64, _: Uuid) {}
    fn clear(&self) {}
    fn remove(&self, _: Uuid) {}
}

trait Presenter {
    fn deliver(&self, serial: u64, key: Uuid);
    fn discard(&self, key: Uuid);
}

impl Presenter for Center {
    fn deliver(&self, serial: u64, key: Uuid) {
        self.show(serial, key);
    }
    fn discard(&self, key: Uuid) {
        self.remove(key);
    }
}

#[derive(Debug)]
enum Response {
    Permission(u64, bool),
    Prepared(u64, String, Option<Uuid>),
    Shown(u64, Uuid, bool),
    Open(Uuid),
    Route(u64, u64, Option<String>),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Consent {
    #[default]
    Off,
    Requesting,
    Allowed,
    Denied,
}

#[derive(Default)]
struct Session {
    epoch: Option<u64>,
    serial: u64,
    consent: Consent,
    inbox: Option<Arc<Mutex<NotificationInbox>>>,
    prepare: Option<AbortHandle>,
}

impl Session {
    fn accepts(&self, serial: u64) -> bool {
        self.serial == serial && self.consent == Consent::Allowed
    }

    fn authorization(&mut self, serial: u64, allowed: bool) -> bool {
        if self.serial != serial || self.consent != Consent::Requesting {
            return false;
        }
        self.consent = if allowed {
            Consent::Allowed
        } else {
            Consent::Denied
        };
        true
    }

    fn present(&self, center: &impl Presenter, serial: u64, key: Uuid, is_focused: bool) {
        if self.accepts(serial) && !is_focused {
            center.deliver(serial, key);
        }
    }

    fn did_present(&self, center: &impl Presenter, serial: u64, key: Uuid, success: bool) {
        // An asynchronous add can complete after logout/off.
        if !self.accepts(serial) || !success {
            center.discard(key);
        }
    }

    fn reset(&mut self, epoch: Option<u64>) {
        if let Some(task) = self.prepare.take() {
            task.abort();
        }
        self.serial = self.serial.wrapping_add(1);
        self.epoch = epoch;
        self.consent = Consent::Off;
        self.inbox = None;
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
        self.session.borrow_mut().reset(None);
        if let Some(center) = &self.center {
            center.clear();
        }
    }
}

fn labels(window: &Postroom, consent: Consent) {
    let (action, description) = match consent {
        Consent::Off => ("Enable direct message alerts", "Off · No message previews"),
        Consent::Requesting => (
            "Requesting permission…",
            "macOS will ask whether to allow alerts",
        ),
        Consent::Allowed => (
            "Disable direct message alerts",
            "On for this session · No previews",
        ),
        Consent::Denied => (
            "Enable direct message alerts",
            "Not allowed in macOS Notifications",
        ),
    };
    window.set_notification_action(action.into());
    window.set_notification_status(description.into());
}

fn focus_room(window: &Postroom, state: &Ui) -> Option<String> {
    if native_unobscured() && window.get_channel_readable() {
        state.lock().unwrap().view.selection.room.clone()
    } else {
        None
    }
}

fn sync(window: &Postroom, slot: &ClientSlot, session: &mut Session, center: &Center) {
    let epoch = slot.lock().unwrap().as_ref().map(|(_, epoch)| *epoch);
    if epoch != session.epoch {
        session.reset(epoch);
        center.clear();
        labels(window, Consent::Off);
    }
}

pub fn wire(
    window: &Postroom,
    state: &Ui,
    slot: &ClientSlot,
    commands: &Sender,
    navigation: &Navigation,
    runtime: Handle,
    mut events: mpsc::Receiver<(u64, DirectPostEvent)>,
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
    window.set_supports_notifications(true);
    labels(window, Consent::Off);
    window.on_toggle_notifications({
        let (window, slot, session, native) = (
            window.as_weak(),
            slot.clone(),
            session.clone(),
            native.clone(),
        );
        move || {
            let Some(window) = window.upgrade() else {
                return;
            };
            let mut session = session.borrow_mut();
            sync(&window, &slot, &mut session, &native);
            let Some(epoch) = session.epoch else {
                return;
            };
            match session.consent {
                Consent::Requesting => {}
                Consent::Allowed => {
                    session.reset(Some(epoch));
                    native.clear();
                    labels(&window, session.consent);
                }
                _ => {
                    session.serial = session.serial.wrapping_add(1);
                    session.consent = Consent::Requesting;
                    labels(&window, session.consent);
                    native.ask(session.serial);
                }
            }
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
        sync(&window, &slot, &mut session, &native);
        while let Ok(response) = responses.try_recv() {
            match response {
                Response::Permission(serial, allowed) => {
                    if session.authorization(serial, allowed) {
                        if allowed
                            && let Some((client, epoch)) = slot.lock().unwrap().as_ref()
                            && Some(*epoch) == session.epoch
                        {
                            let mut inbox = NotificationInbox::new(client);
                            inbox.set_enabled(true);
                            session.inbox = Some(Arc::new(Mutex::new(inbox)));
                        }
                        labels(&window, session.consent);
                    }
                }
                Response::Prepared(serial, room, key) => {
                    if session.accepts(serial) {
                        session.prepare = None;
                        if let Some(key) = key {
                            session.present(
                                &*native,
                                serial,
                                key,
                                focus_room(&window, &state).as_deref() == Some(room.as_str()),
                            );
                        }
                    }
                }
                Response::Shown(serial, key, success) => {
                    session.did_present(&*native, serial, key, success);
                }
                Response::Open(key) => {
                    if let Some(inbox) = session.inbox.clone()
                        && let Some((client, epoch)) = slot.lock().unwrap().clone()
                        && Some(epoch) == session.epoch
                    {
                        let serial = session.serial;
                        let intent = navigation.load(std::sync::atomic::Ordering::Acquire);
                        let out = out.clone();
                        runtime.spawn(async move {
                            let post = inbox.lock().await.take(&client, key);
                            let _ = out.send(Response::Route(serial, intent, post));
                        });
                    }
                }
                Response::Route(serial, intent, post) => {
                    if session.accepts(serial)
                        && intent == navigation.load(std::sync::atomic::Ordering::Acquire)
                        && let (Some(epoch), Some(post)) = (session.epoch, post)
                        && slot
                            .lock()
                            .unwrap()
                            .as_ref()
                            .is_some_and(|(_, observed)| *observed == epoch)
                    {
                        let _ = commands.send(Command::OpenOriginal(
                            epoch,
                            next_navigation(&navigation),
                            post,
                            false,
                        ));
                    }
                }
            }
        }
        if session.consent != Consent::Allowed {
            while events.try_recv().is_ok() {}
        } else if session.prepare.is_none()
            && let Ok((event_epoch, event)) = events.try_recv()
            && let Some(inbox) = session.inbox.clone()
            && let Some((client, epoch)) = slot.lock().unwrap().clone()
            && event_epoch == epoch
            && Some(epoch) == session.epoch
        {
            let (serial, room, visible, out) = (
                session.serial,
                event.room().to_owned(),
                focus_room(&window, &state),
                out.clone(),
            );
            session.prepare = Some(
                runtime
                    .spawn(async move {
                        let key = inbox
                            .lock()
                            .await
                            .prepare(&client, &event, visible.as_deref())
                            .await
                            .ok()
                            .flatten();
                        let _ = out.send(Response::Prepared(serial, room, key));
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
        fn deliver(&self, _: u64, key: Uuid) {
            self.delivered.borrow_mut().push(key);
        }
        fn discard(&self, key: Uuid) {
            self.removed.borrow_mut().push(key);
        }
    }

    #[test]
    fn mock_center_cannot_enable_denied_or_stale_login() {
        let mut gate = Session {
            epoch: Some(1),
            serial: 7,
            consent: Consent::Requesting,
            ..Default::default()
        };
        let center = MockCenter::default();
        let key = Uuid::new_v4();
        assert!(gate.authorization(7, false));
        gate.present(&center, 7, key, false);
        assert!(center.delivered.borrow().is_empty());
        assert!(!gate.accepts(7));
        assert!(!gate.authorization(7, true));
        gate.serial = 8;
        gate.consent = Consent::Requesting;
        assert!(gate.authorization(8, true));
        assert!(gate.accepts(8));
        gate.present(&center, 8, key, true);
        assert!(center.delivered.borrow().is_empty());
        gate.present(&center, 8, key, false);
        assert_eq!(&*center.delivered.borrow(), &[key]);
        gate.reset(Some(2));
        gate.did_present(&center, 8, key, true);
        assert_eq!(&*center.removed.borrow(), &[key]);
        assert!(!gate.accepts(8));
        assert!(!gate.authorization(8, true));
    }
}
