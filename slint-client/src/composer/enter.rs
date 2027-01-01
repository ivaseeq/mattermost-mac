use crate::{ComposerTools, Postroom, Ui, controller::ClientSlot};
use local_state::LocalState;
use slint::ComponentHandle;
use std::{
    cell::Cell,
    sync::{Arc, Mutex},
};
use tokio::runtime::Handle;

#[derive(Default)]
struct PendingWrite {
    latest: Option<bool>,
    running: bool,
}

struct Writer {
    store: LocalState,
    pending: Mutex<PendingWrite>,
}

impl Writer {
    fn save(
        self: &Arc<Self>,
        runtime: &Handle,
        mode: bool,
        report: impl Fn(bool, bool) + Send + 'static,
    ) {
        let mut pending = self.pending.lock().unwrap();
        pending.latest = Some(mode);
        if pending.running {
            return;
        }
        pending.running = true;
        let writer = self.clone();
        runtime.spawn_blocking(move || {
            loop {
                let mode = {
                    let mut pending = writer.pending.lock().unwrap();
                    let Some(mode) = pending.latest.take() else {
                        pending.running = false;
                        return;
                    };
                    mode
                };
                report(mode, writer.store.set_send_on_return(mode).is_err());
            }
        });
    }
}

pub(super) fn wire(ui: &Postroom, runtime: Handle, clients: ClientSlot, state: Ui) {
    wire_with_store(ui, runtime, clients, state, |server, user| {
        LocalState::open_existing(server, user).ok()
    });
}

#[cfg(test)]
pub(crate) fn wire_return_test_store(
    ui: &Postroom,
    runtime: Handle,
    clients: ClientSlot,
    state: Ui,
    open_store: impl Fn(&str, &str) -> Option<LocalState> + Clone + Send + 'static,
) {
    wire_with_store(ui, runtime, clients, state, open_store);
}

fn wire_with_store(
    ui: &Postroom,
    runtime: Handle,
    clients: ClientSlot,
    state: Ui,
    open_store: impl Fn(&str, &str) -> Option<LocalState> + Clone + Send + 'static,
) {
    let tools = ui.global::<ComposerTools>();
    tools.set_return_mode_ready(false);
    if cfg!(target_os = "macos") {
        tools.set_explicit_send_shortcut("Command+Return".into());
    }
    let weak = ui.as_weak();
    let session = Cell::new(None);
    let requested = Cell::new(false);
    tools.on_return_session_changed(move || {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        let tools = ui.global::<ComposerTools>();
        let epoch = {
            let state = state.lock().unwrap();
            state.view.signed_in.then_some(state.view.epoch)
        };
        if session.replace(epoch) != epoch {
            requested.set(false);
            tools.set_send_on_return(false);
            tools.set_return_mode_ready(false);
            tools.set_return_mode_temporary(false);
            tools.on_choose_return_mode(|_| {});
        }
        let Some(epoch) = epoch.filter(|_| !requested.get()) else {
            return;
        };
        let account = clients
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(_, client_epoch)| *client_epoch == epoch)
            .map(|(client, _)| (client.server().to_owned(), client.me().id.clone()));
        let Some((server, user)) = account else {
            return;
        };

        // A managed frame may arrive before the client slot is populated.
        // Only mark the load as requested once the matching client exists.
        requested.set(true);
        let open_store = open_store.clone();
        let (weak, state, executor) = (weak.clone(), state.clone(), runtime.clone());
        runtime.spawn_blocking(move || {
            let store = open_store(&server, &user);
            let saved = store.as_ref().and_then(|store| store.send_on_return().ok());
            let writer = store.map(|store| {
                Arc::new(Writer {
                    store,
                    pending: Mutex::default(),
                })
            });
            let _ = weak.upgrade_in_event_loop(move |ui| {
                if !active(&state, epoch) {
                    return;
                }
                let tools = ui.global::<ComposerTools>();
                tools.set_send_on_return(saved.unwrap_or_default());
                tools.set_return_mode_ready(true);
                tools.set_return_mode_temporary(saved.is_none());

                let weak = ui.as_weak();
                tools.on_choose_return_mode(move |enabled| {
                    if !active(&state, epoch) {
                        return;
                    }
                    let Some(ui) = weak.upgrade() else {
                        return;
                    };
                    ui.global::<ComposerTools>().set_send_on_return(enabled);
                    if let Some(writer) = &writer {
                        let (weak, state) = (weak.clone(), state.clone());
                        writer.save(&executor, enabled, move |mode, failed| {
                            let state = state.clone();
                            let _ = weak.upgrade_in_event_loop(move |ui| {
                                if active(&state, epoch) {
                                    let tools = ui.global::<ComposerTools>();
                                    if tools.get_send_on_return() == mode {
                                        tools.set_return_mode_temporary(failed);
                                    }
                                }
                            });
                        });
                    }
                });
            });
        });
    });
}

fn active(state: &Ui, epoch: u64) -> bool {
    let state = state.lock().unwrap();
    state.view.signed_in && state.view.epoch == epoch
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Navigation, Snapshot, Visibility, render};
    use mm_client::Client;
    use std::{collections::VecDeque, sync::mpsc, time::Duration};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::mpsc as async_mpsc,
        time::{sleep, timeout},
    };

    const WAIT: Duration = Duration::from_secs(8);

    async fn client(password_login: bool, user: &'static str) -> Client {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        let responder = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }
            if password_login {
                assert!(request.starts_with(b"POST /api/v4/users/login "));
                let headers = String::from_utf8(request).unwrap();
                let length = headers
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                    .unwrap()
                    .1
                    .trim()
                    .parse()
                    .unwrap();
                socket.read_exact(&mut vec![0; length]).await.unwrap();
            } else {
                assert!(request.starts_with(b"GET /api/v4/users/me "));
            }
            let body = format!(r#"{{"id":"{user}","username":"{user}"}}"#);
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nToken: fixture-token\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(reply.as_bytes()).await.unwrap();
        });
        let client = if password_login {
            Client::login(&server, user, "fixture-password").await
        } else {
            Client::resume(&server, "fixture-token").await
        }
        .unwrap();
        responder.await.unwrap();
        client
    }

    async fn exercise(runtime: Handle, password_login: bool) {
        let a = client(password_login, "account-a").await;
        let b = client(false, "account-b").await;
        let directory = tempfile::tempdir().unwrap();
        LocalState::open_at(directory.path(), a.server(), &a.me().id)
            .unwrap()
            .set_send_on_return(true)
            .unwrap();
        LocalState::open_at(directory.path(), b.server(), &b.me().id)
            .unwrap()
            .set_send_on_return(false)
            .unwrap();
        let (release_a, wait_a) = mpsc::channel();
        let (release_b, wait_b) = mpsc::channel();
        let gates = Arc::new(Mutex::new(VecDeque::from([
            None,
            Some(wait_a),
            Some(wait_b),
        ])));
        let (started, mut loads) = async_mpsc::unbounded_channel();
        let path = directory.path().to_owned();
        let ui = Postroom::new().unwrap();
        let tools = ui.global::<ComposerTools>();
        let state = Ui::default();
        let clients = ClientSlot::default();
        let navigation = Navigation::default();
        let visibility = Visibility::default();
        wire_with_store(
            &ui,
            runtime,
            clients.clone(),
            state.clone(),
            move |server, user| {
                let gate = gates
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("only one load per epoch");
                started.send(user.to_owned()).unwrap();
                if let Some(gate) = gate {
                    gate.recv_timeout(WAIT).unwrap();
                }
                LocalState::open_at(&path, server, user).ok()
            },
        );
        let frame = |epoch, busy| {
            render(
                &ui,
                &state,
                &navigation,
                &visibility,
                Arc::new(Snapshot {
                    signed_in: true,
                    epoch,
                    busy,
                    ..Default::default()
                }),
            )
        };
        // The signed-in frame precedes the catalog. The confirmed frame has the same epoch.
        frame(1, true);
        assert!(!tools.get_return_mode_ready());
        assert!(loads.try_recv().is_err());
        *clients.lock().unwrap() = Some((a.clone(), 1));
        frame(1, false);
        frame(1, false);
        assert_eq!(loads.recv().await.as_deref(), Some("account-a"));
        while !tools.get_return_mode_ready() {
            sleep(Duration::from_millis(5)).await;
        }
        assert!(tools.get_send_on_return());

        *clients.lock().unwrap() = Some((a, 2));
        frame(2, false);
        assert_eq!(loads.recv().await.as_deref(), Some("account-a"));
        *clients.lock().unwrap() = Some((b, 3));
        frame(3, false);
        release_a.send(()).unwrap();
        assert_eq!(loads.recv().await.as_deref(), Some("account-b"));
        // The only blocking worker queued A's UI completion before starting B.
        let (flushed, flush) = tokio::sync::oneshot::channel();
        slint::invoke_from_event_loop(move || flushed.send(()).unwrap()).unwrap();
        flush.await.unwrap();
        assert!(!tools.get_return_mode_ready());
        assert!(!tools.get_send_on_return());
        release_b.send(()).unwrap();
        while !tools.get_return_mode_ready() {
            sleep(Duration::from_millis(5)).await;
        }
        assert!(!tools.get_send_on_return());
    }

    fn run(password_login: bool) {
        if !crate::slint_event_loop_test::enter() {
            return;
        }
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let _entered = runtime.enter();
        let handle = runtime.handle().clone();
        slint::spawn_local(async move {
            let result = timeout(WAIT * 2, exercise(handle, password_login)).await;
            slint::quit_event_loop().unwrap();
            result.expect("Return mode did not settle on the confirmed account");
        })
        .unwrap();
        slint::run_event_loop_until_quit().unwrap();
    }

    #[test]
    fn login_loads_saved_return_mode_when_catalog_becomes_ready() {
        run(true);
    }

    #[test]
    fn resume_loads_saved_return_mode_when_catalog_becomes_ready() {
        run(false);
    }
}
