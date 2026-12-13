use crate::{ComposerTools, Postroom, Ui, controller::ClientSlot};
use local_state::LocalState;
use slint::ComponentHandle;
use std::sync::{Arc, Mutex};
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
    let tools = ui.global::<ComposerTools>();
    tools.set_return_mode_ready(false);
    if cfg!(target_os = "macos") {
        tools.set_explicit_send_shortcut("Command+Return".into());
    }
    let weak = ui.as_weak();
    tools.on_return_session_changed(move || {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        let tools = ui.global::<ComposerTools>();
        tools.set_send_on_return(false);
        tools.set_return_mode_ready(false);
        tools.set_return_mode_temporary(false);
        tools.on_choose_return_mode(|_| {});

        let epoch = {
            let state = state.lock().unwrap();
            if !state.view.signed_in {
                return;
            }
            state.view.epoch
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

        let (weak, state, executor) = (weak.clone(), state.clone(), runtime.clone());
        runtime.spawn_blocking(move || {
            let store = LocalState::open_existing(&server, &user).ok();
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
