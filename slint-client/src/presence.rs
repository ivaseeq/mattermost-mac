use std::{cell::RefCell, rc::Rc};

use mm_client::{Client, Error, Presence, PresenceUpdate, SelfPresence};
use slint::{ComponentHandle, Weak};
use tokio::{runtime::Handle, sync::oneshot, task::AbortHandle};

use crate::{Availability, Postroom, controller::ClientSlot};
mod custom_status;

#[derive(Clone, Eq, PartialEq)]
struct Owner {
    epoch: u64,
    server: String,
    user: String,
}

impl Owner {
    fn new(client: &Client, epoch: u64) -> Self {
        Self {
            epoch,
            server: client.server().into(),
            user: client.me().id.clone(),
        }
    }

    fn matches(&self, client: &Client, epoch: u64) -> bool {
        self.epoch == epoch && self.server == client.server() && self.user == client.me().id
    }
}

#[derive(Default)]
struct State {
    owner: Option<Owner>,
    current: Option<SelfPresence>,
    request: u64,
    job: Option<AbortHandle>,
    watch_stop: Option<oneshot::Sender<()>>,
    custom: custom_status::Editor,
}

#[derive(Clone)]
enum Request {
    Read,
    Apply {
        expected: SelfPresence,
        selected: Presence,
    },
    Custom(custom_status::Request),
}

enum Reply {
    Status(SelfPresence),
    Update(PresenceUpdate),
    Custom(custom_status::Reply),
}

pub(crate) struct Dialog {
    window: Weak<Postroom>,
    runtime: Handle,
    slot: ClientSlot,
    displayed_epoch: Box<dyn Fn() -> Option<u64>>,
    state: RefCell<State>,
}

pub(crate) fn wire(
    window: &Postroom,
    runtime: Handle,
    slot: ClientSlot,
    displayed_epoch: impl Fn() -> Option<u64> + 'static,
) -> Rc<Dialog> {
    let dialog = Rc::new(Dialog {
        window: window.as_weak(),
        runtime,
        slot,
        displayed_epoch: Box::new(displayed_epoch),
        state: RefCell::default(),
    });
    let global = window.global::<Availability>();
    let panel = dialog.clone();
    global.on_open(move || panel.open());
    let panel = dialog.clone();
    global.on_close(move || panel.close());
    let panel = dialog.clone();
    global.on_refresh(move || panel.launch(Request::Read));
    let panel = dialog.clone();
    global.on_apply(move || panel.apply());
    custom_status::wire(&global, &dialog);
    dialog
}

impl Dialog {
    fn current_client(&self) -> Option<(Client, u64)> {
        let session = self.slot.lock().unwrap().clone()?;
        (Some(session.1) == (self.displayed_epoch)()).then_some(session)
    }

    fn open(self: &Rc<Self>) {
        let Some(client) = self.enter() else { return };
        let mut revisions = client.self_presence_changes();
        let mut custom_revisions = client.self_custom_status_changes();
        let (stop, mut stopped) = oneshot::channel();
        self.state.borrow_mut().watch_stop = Some(stop);
        let panel = Rc::downgrade(self);
        if slint::spawn_local(async move {
            loop {
                let custom = tokio::select! {
                    _ = &mut stopped => return,
                    update = revisions.changed() => {
                        if update.is_err() { return; }
                        false
                    }
                    update = custom_revisions.changed() => {
                        if update.is_err() { return; }
                        true
                    }
                };
                let Some(panel) = panel.upgrade() else { return };
                let Some(window) = panel.window.upgrade() else {
                    return;
                };
                if window.global::<Availability>().get_custom_mode() == custom
                    && panel.state.borrow().job.is_none()
                {
                    panel.launch(if custom {
                        Request::Custom(custom_status::Request::Read(custom_status::Read::Live))
                    } else {
                        Request::Read
                    });
                }
            }
        })
        .is_err()
        {
            self.close();
            return;
        }
        self.launch(Request::Read);
    }

    fn enter(&self) -> Option<Client> {
        self.close();
        let window = self.window.upgrade()?;
        let (client, epoch) = self.current_client()?;
        self.state.borrow_mut().owner = Some(Owner::new(&client, epoch));
        window.global::<Availability>().set_visible(true);
        Some(client)
    }

    fn close(&self) {
        let mut state = self.state.borrow_mut();
        if let Some(job) = state.job.take() {
            job.abort();
        }
        state.owner = None;
        state.current = None;
        state.custom = Default::default();
        state.watch_stop = None;
        state.request = state.request.wrapping_add(1);
        drop(state);
        if let Some(window) = self.window.upgrade() {
            let global = window.global::<Availability>();
            global.set_visible(false);
            global.set_busy(false);
            global.set_current("".into());
            global.set_selected("".into());
            global.set_editable(false);
            global.set_timed_dnd(false);
            global.set_feedback("".into());
            custom_status::reset(&global);
        }
    }

    fn apply(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let global = window.global::<Availability>();
        let Some(expected) = self.state.borrow().current.filter(|value| value.editable()) else {
            return;
        };
        let Some(selected) = Presence::from_wire(global.get_selected().as_str())
            .filter(|status| *status != Presence::OutOfOffice)
        else {
            return;
        };
        self.launch(Request::Apply { expected, selected });
    }

    fn launch(self: &Rc<Self>, request: Request) {
        if let Some(job) = self.begin(request)
            && slint::spawn_local(job).is_err()
        {
            self.close();
        }
    }

    fn begin(self: &Rc<Self>, request: Request) -> Option<impl Future<Output = ()> + use<>> {
        let window = self.window.upgrade()?;
        let owner = self.state.borrow().owner.clone()?;
        let session = self.current_client();
        let Some((client, epoch)) = session.filter(|(client, epoch)| owner.matches(client, *epoch))
        else {
            self.close();
            return None;
        };
        let global = window.global::<Availability>();
        let custom = matches!(&request, Request::Custom(_));
        if global.get_custom_mode() != custom {
            return None;
        }
        let mut state = self.state.borrow_mut();
        if state.job.is_some() {
            return None;
        }
        state.request = state.request.wrapping_add(1);
        let generation = state.request;
        let revisions = if custom {
            client.self_custom_status_changes()
        } else {
            client.self_presence_changes()
        };
        let started = *revisions.borrow();
        let write_revision = revisions.clone();
        let slot = self.slot.clone();
        let scope = owner.clone();
        let operation = request.clone();
        let job = self.runtime.spawn(async move {
            let still_current = || {
                *write_revision.borrow() == started
                    && slot
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|(client, current)| scope.matches(client, *current))
            };
            match operation {
                Request::Read => client.self_presence().await.map(Reply::Status),
                Request::Apply { expected, selected } => client
                    .update_self_presence(expected, selected, still_current)
                    .await
                    .map(Reply::Update),
                Request::Custom(request) => request
                    .execute(&client, still_current)
                    .await
                    .map(Reply::Custom),
            }
        });
        state.job = Some(job.abort_handle());
        drop(state);
        global.set_busy(true);
        if matches!(&request, Request::Apply { .. }) {
            global.set_feedback("".into());
        }
        let panel = self.clone();
        Some(async move {
            let reply = job.await.unwrap_or(Err(Error::Transport));
            // A queued completion for a dismissed panel must not affect a later open.
            if generation != panel.state.borrow().request {
                return;
            }
            if panel.current_client().is_none_or(|(client, current)| {
                current != epoch || !owner.matches(&client, current)
            }) {
                panel.close();
                return;
            }
            panel.state.borrow_mut().job = None;
            let Some(window) = panel.window.upgrade() else {
                return;
            };
            let global = window.global::<Availability>();
            let newer_live = *revisions.borrow() != started;
            if let Request::Custom(request) = request {
                panel.finish_custom(
                    &global,
                    request,
                    reply.and_then(|reply| match reply {
                        Reply::Custom(reply) => Ok(reply),
                        _ => Err(Error::InvalidResponse),
                    }),
                    newer_live,
                );
            } else {
                panel.finish(&global, request, reply, newer_live);
            }
        })
    }

    fn finish(
        self: &Rc<Self>,
        global: &Availability<'_>,
        request: Request,
        reply: Result<Reply, Error>,
        newer_live: bool,
    ) {
        let snapshot = match reply {
            Ok(Reply::Status(current)) => {
                // An automatic refresh must not silently rebase a choice
                // made against an earlier status on a different baseline.
                let changed = self.state.borrow().current != Some(current);
                if changed && !global.get_selected().is_empty() {
                    global.set_selected("".into());
                    global.set_feedback("changed".into());
                } else if matches!(
                    global.get_feedback().as_str(),
                    "read-failed" | "read-denied" | "unconfirmed" | "write-denied"
                ) || (changed && global.get_feedback() == "saved")
                {
                    global.set_feedback("".into());
                }
                Some(current)
            }
            Ok(Reply::Update(PresenceUpdate::Invalidated)) => {
                global.set_selected("".into());
                global.set_feedback("changed".into());
                None
            }
            Ok(Reply::Update(PresenceUpdate::ChangedBeforeWrite(current))) => {
                global.set_selected("".into());
                global.set_feedback("changed".into());
                Some(current)
            }
            Ok(Reply::Update(PresenceUpdate::Readback(current))) => {
                let Request::Apply { selected, .. } = request else {
                    return;
                };
                global.set_selected("".into());
                global.set_feedback(
                    if current.confirms(selected) {
                        "saved"
                    } else {
                        "unconfirmed"
                    }
                    .into(),
                );
                Some(current)
            }
            Err(error) => {
                global.set_selected("".into());
                let denied = matches!(error.status(), Some(401 | 403));
                let message = match (request, denied) {
                    (Request::Read, true) => "read-denied",
                    (Request::Read, false) => "read-failed",
                    (Request::Apply { .. }, true) => "write-denied",
                    (Request::Apply { .. }, false) => "unconfirmed",
                    (Request::Custom(_), _) => return,
                };
                global.set_feedback(message.into());
                None
            }
            Ok(Reply::Custom(_)) => return,
        };
        let snapshot = snapshot.filter(|_| !newer_live);
        self.state.borrow_mut().current = snapshot;
        global.set_current(
            snapshot
                .map(|value| value.status.as_wire())
                .unwrap_or_default()
                .into(),
        );
        global.set_timed_dnd(snapshot.is_some_and(SelfPresence::has_timed_dnd));
        global.set_editable(snapshot.is_some_and(SelfPresence::editable));
        if newer_live {
            self.launch(Request::Read);
        } else {
            global.set_busy(false);
        }
    }
}

#[cfg(test)]
mod tests;
