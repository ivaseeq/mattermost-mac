mod appearance;
mod channel_directory;
mod composer;
mod controller;
mod draft_io;
mod drafts_panel;
#[cfg(target_os = "linux")]
mod file_portal;
mod forward;
mod media;
mod navigation_history;
mod notifications;
mod post_actions;
mod posting_access;
mod presence;
mod quick_switch;
mod reactions;
mod rich_body;
mod room_membership;
mod shutdown;
mod sidebar_categories;
mod sidebar_filter;
mod thread_inbox;
#[cfg(test)]
mod timeline_focus_test;
#[cfg(target_os = "macos")]
mod window_state;
mod workspace;

use controller::{ClientSlot, Command, Navigation, PostLine, Snapshot, Visibility, VisibleRoom};
use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};
use slint::{ComponentHandle, FilterModel, Model, ModelRc, Timer, TimerMode, VecModel};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    sync::{Arc, Mutex, atomic::Ordering},
    time::Duration,
};
use tokio::{sync::mpsc, time::Instant};
use workspace::{Destination, Draft};

slint::include_modules!();

#[cfg(test)]
mod sign_in_tests {
    use super::*;
    use slint::{PhysicalSize, platform::WindowEvent};

    #[test]
    fn authenticator_retry_uses_only_the_code_and_escape_returns_to_an_empty_password() {
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1180, 700));
        ui.show().unwrap();
        let logins = Rc::new(RefCell::new(Vec::new()));
        let submitted = logins.clone();
        ui.on_login(move |server, name, password| {
            assert_eq!(server.as_str(), "https://mattermost.example.com");
            assert_eq!(name.as_str(), "fixture-user");
            submitted.borrow_mut().push(password.to_string());
        });
        let codes = Rc::new(RefCell::new(Vec::new()));
        let submitted = codes.clone();
        ui.on_verify_code(move |code| submitted.borrow_mut().push(code.to_string()));
        let target = ui.as_weak();
        ui.on_cancel_verification(move || target.unwrap().set_mfa_required(false));
        let press = |key: &str| {
            ui.window()
                .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
            ui.window()
                .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(32));
        };

        press("https://mattermost.example.com");
        press("\n");
        press("fixture-user");
        press("\n");
        press("fixture-password");
        press("\n");
        assert_eq!(logins.borrow().as_slice(), ["fixture-password"]);

        ui.set_mfa_required(true);
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(32));
        press("123456");
        press("\n");
        press("654321");
        press("\n");
        assert_eq!(codes.borrow().as_slice(), ["123456", "654321"]);
        assert_eq!(logins.borrow().len(), 1);

        press("\u{1b}");
        assert!(!ui.get_mfa_required());
        press("\n");
        assert_eq!(logins.borrow().len(), 1);
        press("replacement-password");
        press("\n");
        assert_eq!(
            logins.borrow().as_slice(),
            ["fixture-password", "replacement-password"]
        );
    }
}

thread_local! {
    static ADDONS: RefCell<Option<Addons>> = const { RefCell::new(None) };
}

struct Addons {
    actions: Rc<post_actions::Actions>,
    reactions: Rc<reactions::Reactions>,
    threads: Rc<thread_inbox::Inbox>,
}

#[derive(Default)]
struct UiState {
    view: Arc<Snapshot>,
    #[cfg(target_os = "linux")]
    file_dialog: file_portal::DialogGate,
    edit: u64,
    pending: HashMap<Destination, Draft>,
    positions: HashMap<String, f32>,
    anchors: HashMap<String, StoredAnchor>,
    navigation_history: navigation_history::History,
    forward: Option<forward::Active>,
    forward_serial: u64,
}

#[derive(Clone, Debug, PartialEq)]
struct StoredAnchor {
    post: String,
    offset: f32,
}

impl UiState {
    fn reading_posts(&self, address: &str) -> Option<&[PostLine]> {
        if let Some(root) = address.strip_prefix("thread:") {
            return (self.view.selection.root.as_deref() == Some(root))
                .then_some(&self.view.replies);
        }
        (self.view.selection.room.as_deref() == Some(address)).then_some(&self.view.posts)
    }

    fn remember_anchor(&mut self, address: String, anchor: ReadingAnchor) {
        let Some(posts) = self.reading_posts(&address) else {
            return;
        };
        if anchor.post_id.is_empty() {
            self.anchors.remove(&address);
        } else if anchor.relative_y.is_finite()
            && posts.iter().any(|post| post.id == anchor.post_id.as_str())
        {
            self.anchors.insert(
                address,
                StoredAnchor {
                    post: anchor.post_id.into(),
                    offset: anchor.relative_y,
                },
            );
        }
    }

    fn recall_anchor(&self, address: &str) -> ReadingAnchor {
        let Some(anchor) = self.anchors.get(address) else {
            return ReadingAnchor::default();
        };
        let row = self
            .reading_posts(address)
            .and_then(|posts| posts.iter().position(|post| post.id == anchor.post))
            .and_then(|index| i32::try_from(index).ok());
        ReadingAnchor {
            post_id: anchor.post.as_str().into(),
            row: row.unwrap_or(-1),
            relative_y: anchor.offset,
        }
    }

    fn edit(&mut self, text: String, reply: bool) -> Option<(u64, Destination, Draft)> {
        let key = self.view.selection.destination(reply)?;
        self.edit += 1;
        let draft = Draft {
            text,
            edit: self.edit,
        };
        self.pending.insert(key.clone(), draft.clone());
        Some((self.view.epoch, key, draft))
    }

    fn draft_text(&mut self, view: &Snapshot, reply: bool) -> String {
        let Some(key) = view.selection.destination(reply) else {
            return String::new();
        };
        let saved = if reply {
            &view.reply_draft
        } else {
            &view.draft
        };
        if let Some(pending) = self.pending.get(&key) {
            if pending.edit > saved.edit {
                return pending.text.clone();
            }
            self.pending.remove(&key);
        }
        saved.text.clone()
    }
}

type Ui = Arc<Mutex<UiState>>;
type Sender = mpsc::UnboundedSender<Command>;

fn action_client(
    window: &Postroom,
    slot: ClientSlot,
    commands: Sender,
) -> impl Fn() -> Option<(mm_client::Client, u64)> + 'static {
    let window = window.as_weak();
    move || {
        let (client, epoch) = slot.lock().unwrap().clone()?;
        window.upgrade()?;
        let commands = commands.clone();
        // Send the evidence from the membership GET itself. Waiting for the
        // search, another room, or the originating popup can lose the denial.
        let client = client.on_missing_membership(move |room| {
            let _ = commands.send(Command::MissingMembership {
                epoch,
                // Global results and saved posts can come from a different team.
                team: None,
                room: room.into(),
            });
        });
        Some((client, epoch))
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    #[cfg(target_os = "macos")]
    let window_state = Rc::new(window_state::WindowState::load(&runtime));
    let ui = Postroom::new()?;
    let appearance_writer = appearance::wire(&ui, runtime.handle());
    rich_body::wire(&ui);
    ui.set_teams(ModelRc::new(VecModel::<TeamRow>::default()));
    ui.set_rooms(ModelRc::new(VecModel::<RoomRow>::default()));
    ui.on_filter_rooms(filter_rooms);
    ui.set_posts(ModelRc::new(VecModel::<PostRow>::default()));
    ui.set_replies(ModelRc::new(VecModel::<PostRow>::default()));

    let state = Ui::default();
    wire_sidebar_activity(&ui, &state);
    let slot = ClientSlot::default();
    let visibility = Visibility::default();
    let posting_visibility = controller::posting_access::Visibility::default();
    let navigation = Navigation::default();
    let (commands, receiver) = mpsc::unbounded_channel();
    media::wire_preview(
        &ui,
        runtime.handle().clone(),
        state.clone(),
        slot.clone(),
        navigation.clone(),
        commands.clone(),
    );
    let current_client = {
        let slot = slot.clone();
        move || slot.lock().unwrap().clone()
    };
    presence::wire(&ui, runtime.handle().clone(), slot.clone(), {
        let state = state.clone();
        move || {
            let state = state.lock().unwrap();
            state.view.signed_in.then_some(state.view.epoch)
        }
    });
    let actions = post_actions::wire_actions(
        &ui,
        runtime.handle().clone(),
        action_client(&ui, slot.clone(), commands.clone()),
        {
            let state = state.clone();
            let commands = commands.clone();
            let navigation = navigation.clone();
            let window = ui.as_weak();
            move |id| {
                if let Some(ui) = window.upgrade() {
                    open_action_result(&ui, &state, &commands, &navigation, id);
                }
            }
        },
        {
            let commands = commands.clone();
            move |epoch, change| {
                let _ = commands.send(Command::PostChanged(epoch, change));
            }
        },
        {
            let commands = commands.clone();
            move |epoch, error| {
                let _ = commands.send(Command::Notice(epoch, error));
            }
        },
    );
    ui.global::<PostActions>().on_mark_unread({
        let (state, commands) = (state.clone(), commands.clone());
        move |post| {
            let state = state.lock().unwrap();
            if let Some(room) = state.view.selection.room.as_ref() {
                let _ = commands.send(Command::MarkUnread(
                    state.view.epoch,
                    room.clone(),
                    post.into(),
                ));
            }
        }
    });
    ui.on_open_web_workspace({
        let client_slot = slot.clone();
        let state = state.clone();
        let weak = ui.as_weak();
        move || {
            let Some((client, epoch)) = client_slot.lock().unwrap().clone() else {
                return;
            };
            let target = {
                let state = state.lock().unwrap();
                let view = &state.view;
                if !view.signed_in || view.epoch != epoch {
                    return;
                }
                let post = view
                    .selection
                    .root
                    .as_deref()
                    .or_else(|| view.posts.last().map(|p| p.id.as_str()));
                match post {
                    Some(id) => client.post_permalink(id),
                    None => Ok(client.server().to_owned()),
                }
            };
            if let Some(ui) = weak.upgrade() {
                match target {
                    Ok(url) => ui.global::<PostLinks>().invoke_open(url.into()),
                    Err(_) => {
                        ui.set_error_text("Could not open this conversation in the browser.".into())
                    }
                }
            }
        }
    });
    let threads = thread_inbox::wire(&ui, runtime.handle().clone(), current_client.clone(), {
        let (state, commands, navigation) = (state.clone(), commands.clone(), navigation.clone());
        let window = ui.as_weak();
        move |id| {
            let epoch = state.lock().unwrap().view.epoch;
            let intent = next_ui_navigation(&window, &navigation);
            let _ = commands.send(Command::OpenOriginal(epoch, intent, id, true));
        }
    });
    composer::wire(&ui, runtime.handle().clone(), slot.clone(), state.clone());
    let reactions = reactions::wire_reactions(&ui, runtime.handle().clone(), current_client);
    let reaction_commands = commands.clone();
    reactions.on_confirmed_emoji(move |epoch, post, glyph| {
        let _ = reaction_commands.send(Command::ReactionEmojiUsed(epoch, post, glyph));
    });
    ADDONS.with(|addons| {
        addons.replace(Some(Addons {
            actions,
            reactions,
            threads,
        }))
    });
    quick_switch::wire(&ui);
    wire_callbacks(&ui, &state, &commands, &navigation, &visibility);
    posting_access::wire(&ui, &state, &commands, &posting_visibility);
    navigation_history::wire(&ui, &state, &commands, &navigation);
    drafts_panel::wire(&ui, &state, &commands);
    channel_directory::wire(&ui, &state, &commands);
    sidebar_categories::wire(&ui, &state, &commands);
    #[cfg(target_os = "linux")]
    file_portal::wire(
        &ui,
        &state,
        &commands,
        &visibility,
        &navigation,
        runtime.handle().clone(),
    );
    #[cfg(not(target_os = "linux"))]
    wire_files(&ui, &state, &commands, &visibility, &navigation);
    #[cfg(target_os = "macos")]
    media::wire_paste(&ui, &state, &commands, &navigation);
    let (notification_events, notification_receiver) = mpsc::channel(32);
    let alerts = notifications::wire(
        &ui,
        &state,
        &slot,
        &commands,
        &navigation,
        runtime.handle().clone(),
        notification_receiver,
    );
    let shutdown = Rc::new(shutdown::Shutdown::default());
    let exit_check = shutdown::ExitCheck::wire(
        &ui,
        state.clone(),
        commands.clone(),
        runtime.handle().clone(),
    );
    let reader = track_visibility(
        &ui,
        &state,
        &visibility,
        &posting_visibility,
        #[cfg(target_os = "macos")]
        media::FileDrop::new(&ui, &state, &commands, &navigation),
        #[cfg(target_os = "macos")]
        window_state.clone(),
        #[cfg(target_os = "macos")]
        shutdown.clone(),
    );

    let ui_weak = ui.as_weak();
    let worker = runtime.spawn(controller::run(
        receiver,
        {
            let state = state.clone();
            let navigation = navigation.clone();
            let visibility = visibility.clone();
            move |view| {
                let state = state.clone();
                let navigation = navigation.clone();
                let visibility = visibility.clone();
                let _ = ui_weak.upgrade_in_event_loop(move |ui| {
                    render(&ui, &state, &navigation, &visibility, view);
                });
            }
        },
        slot,
        navigation,
        visibility,
        posting_visibility,
        notification_events,
    ));
    let _ = commands.send(Command::Resume);
    let handle = runtime.handle().clone();
    shutdown.install(move |ui| {
        let mode = exit_check.before_stop(ui, &commands);
        ui.global::<Availability>().invoke_close();
        appearance::close_writer(ui);
        let _ = commands.send(Command::Shutdown(mode));
        #[cfg(target_os = "macos")]
        window_state.save(&handle);
        alerts.shutdown();
        let (controller, appearance) =
            handle.block_on(async { tokio::join!(worker, appearance_writer) });
        controller.and(appearance)
    });
    let result = ui.run();
    reader.stop();
    shutdown.finish(&ui);
    ADDONS.with(|addons| addons.take());
    // The controller has drained its jobs, waited for local data and given
    // cancelled saves a cleanup window. A stalled external volume can still
    // have a write in the kernel. Do not wait indefinitely on runtime drop.
    runtime.shutdown_timeout(Duration::ZERO);
    shutdown.result()?;
    result?;
    Ok(())
}

fn next_navigation(navigation: &Navigation) -> u64 {
    navigation.fetch_add(1, Ordering::AcqRel) + 1
}

fn next_ui_navigation(window: &slint::Weak<Postroom>, navigation: &Navigation) -> u64 {
    let intent = next_navigation(navigation);
    if let Some(ui) = window.upgrade() {
        rich_body::reading::close(&ui);
        forward::close(&ui);
    }
    intent
}

fn open_action_result(
    ui: &Postroom,
    state: &Ui,
    commands: &Sender,
    navigation: &Navigation,
    id: String,
) {
    let epoch = state.lock().unwrap().view.epoch;
    let intent = next_navigation(navigation);
    rich_body::reading::close(ui);
    let sent = commands
        .send(Command::OpenOriginal(epoch, intent, id, false))
        .is_ok();
    // A return must not restore the result list over a route which could
    // still replace the conversation underneath it.
    if sent {
        suspend_search_return(ui);
    }
}

/// A second navigation can start after Back has already fetched the posts,
/// while membership checks are still in flight. Discard that read even if
/// the pending route's snapshots cannot replace the current conversation.
fn suspend_search_return(ui: &Postroom) {
    // Notification navigation also enters here before its first snapshot.
    rich_body::reading::close(ui);
    let panel = ui.global::<PostActions>();
    // A channel file has no parked search. Closing it also retires the
    // verification whose completion would otherwise start a later route.
    if panel.get_channel_files_mode() {
        panel.invoke_close();
    }
    if panel.get_can_return_to_results() {
        if panel.get_checking_return() {
            // On a parked search Reload only invalidates the pending read.
            panel.invoke_reload();
        }
        panel.set_opening_original(true);
    }
}

fn wire_callbacks(
    ui: &Postroom,
    state: &Ui,
    commands: &Sender,
    navigation: &Navigation,
    visibility: &Visibility,
) {
    ui.on_find_post_row(find_post_row);
    rich_body::reading::wire(ui, state, navigation, visibility);
    forward::wire(ui, state, commands, navigation, visibility);
    ui.on_cancel_upload({
        let (state, commands, navigation) = (state.clone(), commands.clone(), navigation.clone());
        move |batch, reply| {
            let Ok(batch) = batch.as_str().parse::<u64>() else {
                return;
            };
            let state = state.lock().unwrap();
            if let Some(scope) = controller::AttachmentScope::capture(
                &state.view,
                navigation.load(Ordering::Acquire),
                reply,
            ) {
                let _ = commands.send(Command::CancelUpload(scope, batch));
            }
        }
    });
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
    ui.on_open_browser_sign_in({
        let weak = ui.as_weak();
        move |server| {
            let result = mm_client::Client::browser_workspace(server.as_str())
                .map_err(|error| error.to_string())
                .and_then(|url| {
                    webbrowser::open(url.as_str())
                        .map_err(|_| "Could not open your workspace in the browser.".to_owned())
                });
            if let Some(ui) = weak.upgrade() {
                ui.set_browser_sign_in_error(result.err().unwrap_or_default().into());
            }
        }
    });
    ui.on_select_team({
        let (state, commands, navigation) = (state.clone(), commands.clone(), navigation.clone());
        let window = ui.as_weak();
        move |id| {
            let epoch = state.lock().unwrap().view.epoch;
            let _ = commands.send(Command::SelectTeam(
                epoch,
                next_ui_navigation(&window, &navigation),
                id.into(),
            ));
        }
    });
    ui.on_select_room({
        let (state, commands, navigation) = (state.clone(), commands.clone(), navigation.clone());
        let window = ui.as_weak();
        move |id| {
            let displayed = Arc::clone(&state.lock().unwrap().view);
            let _ = commands.send(Command::SelectRoom(
                displayed.epoch,
                next_ui_navigation(&window, &navigation),
                displayed.selection.team.clone(),
                id.into(),
            ));
        }
    });
    ui.on_quick_switch_current({
        let (state, navigation) = (state.clone(), navigation.clone());
        move |id| {
            let state = state.lock().unwrap();
            quick_switch::is_current(&state.view, navigation.load(Ordering::Acquire), id.as_str())
        }
    });
    ui.on_set_favorite({
        let (state, commands) = (state.clone(), commands.clone());
        move |id, favorite| {
            let state = state.lock().unwrap();
            let _ = commands.send(Command::SetFavorite(
                state.view.epoch,
                state.view.selection.team.clone(),
                id.into(),
                favorite,
            ));
        }
    });
    ui.on_open_thread({
        let (state, commands, navigation) = (state.clone(), commands.clone(), navigation.clone());
        let window = ui.as_weak();
        move |id| {
            let view = state.lock().unwrap().view.clone();
            if let Some(room) = view.selection.room.clone() {
                let _ = commands.send(Command::OpenThread(
                    view.epoch,
                    next_ui_navigation(&window, &navigation),
                    room,
                    id.into(),
                ));
            }
        }
    });
    ui.on_close_thread({
        let (state, commands, navigation) = (state.clone(), commands.clone(), navigation.clone());
        let window = ui.as_weak();
        move || {
            let view = state.lock().unwrap().view.clone();
            if let Some(root) = view.selection.root.clone() {
                let _ = commands.send(Command::CloseThread(
                    view.epoch,
                    next_ui_navigation(&window, &navigation),
                    root,
                ));
            }
        }
    });
    ui.on_change_draft({
        let (state, commands) = (state.clone(), commands.clone());
        move |text, reply| {
            if let Some((epoch, key, draft)) = state.lock().unwrap().edit(text.into(), reply) {
                let _ = commands.send(Command::Edit(epoch, key, draft));
            }
        }
    });
    for reply in [false, true] {
        let (state, commands) = (state.clone(), commands.clone());
        let send = move |text: slint::SharedString| {
            let mut state = state.lock().unwrap();
            let Some(key) = state.view.selection.destination(reply) else {
                return;
            };
            // Submit uses the latest edit revision without making an unchanged
            // editor look like a new edit during delivery recovery.
            let saved = if reply {
                &state.view.reply_draft
            } else {
                &state.view.draft
            };
            let draft = state.pending.get(&key).unwrap_or(saved);
            let mut draft = draft.clone();
            if draft.text != text.as_str() {
                state.edit += 1;
                draft = Draft {
                    text: text.into(),
                    edit: state.edit,
                };
                state.pending.insert(key.clone(), draft.clone());
            }
            let files = if reply {
                &state.view.reply_files
            } else {
                &state.view.draft_files
            };
            let file_ids = files.iter().map(|file| file.id.clone()).collect();
            let _ = commands.send(Command::Send(state.view.epoch, key, draft, file_ids));
        };
        if reply {
            ui.on_send_reply(send);
        } else {
            ui.on_send_post(send);
        }
    }
    ui.on_discard_send({
        let (state, commands) = (state.clone(), commands.clone());
        move |reply, id| {
            let state = state.lock().unwrap();
            if let Some(key) = state.view.selection.destination(reply) {
                let _ = commands.send(Command::Discard(state.view.epoch, key, id.into()));
            }
        }
    });
    ui.on_check_delivery({
        let (state, commands) = (state.clone(), commands.clone());
        move |reply, id| {
            let state = state.lock().unwrap();
            if let Some(key) = state.view.selection.destination(reply) {
                let _ = commands.send(Command::CheckDelivery(state.view.epoch, key, id.into()));
            }
        }
    });
    ui.on_load_older({
        let (state, commands) = (state.clone(), commands.clone());
        move || {
            let _ = commands.send(Command::LoadOlder(state.lock().unwrap().view.epoch));
        }
    });
    ui.on_refresh({
        let (state, commands) = (state.clone(), commands.clone());
        move || {
            let _ = commands.send(Command::Refresh(state.lock().unwrap().view.epoch));
        }
    });
    ui.on_sign_out({
        let (state, commands, visibility) = (state.clone(), commands.clone(), visibility.clone());
        let window = ui.as_weak();
        move || {
            if let Some(window) = window.upgrade() {
                window.global::<Drafts>().invoke_close();
            }
            *visibility.lock().unwrap() = None;
            #[allow(unused_mut)]
            let mut current = state.lock().unwrap();
            #[cfg(target_os = "linux")]
            current.file_dialog.invalidate();
            let _ = commands.send(Command::SignOut(current.view.epoch));
        }
    });
    ui.on_save_reading_position({
        let state = state.clone();
        move |id, offset| {
            let mut state = state.lock().unwrap();
            if state.view.signed_in && !id.is_empty() {
                state.positions.insert(id.into(), offset.max(0.0));
            }
        }
    });
    ui.on_restore_reading_position({
        let state = state.clone();
        move |id| {
            state
                .lock()
                .unwrap()
                .positions
                .get(id.as_str())
                .copied()
                .unwrap_or_default()
        }
    });
    ui.on_remember_reading_anchor({
        let state = state.clone();
        move |address, anchor| {
            state
                .lock()
                .unwrap()
                .remember_anchor(address.into(), anchor)
        }
    });
    ui.on_recall_reading_anchor({
        let state = state.clone();
        move |address| state.lock().unwrap().recall_anchor(address.as_str())
    });
}

#[cfg(not(target_os = "linux"))]
fn wire_files(
    ui: &Postroom,
    state: &Ui,
    commands: &Sender,
    visibility: &Visibility,
    navigation: &Navigation,
) {
    ui.on_attach_file({
        let (state, commands, visibility, navigation) = (
            state.clone(),
            commands.clone(),
            visibility.clone(),
            navigation.clone(),
        );
        move |reply| {
            let (epoch, scope) = {
                let state = state.lock().unwrap();
                let intent = navigation.load(Ordering::Acquire);
                let Some(scope) = controller::AttachmentScope::capture(&state.view, intent, reply)
                else {
                    return;
                };
                (state.view.epoch, scope)
            };
            *visibility.lock().unwrap() = None;
            let selected = media::pick_files();
            let state = state.lock().unwrap();
            if !scope.matches(&state.view, navigation.load(Ordering::Acquire)) {
                return;
            }
            match selected {
                Ok(Some(paths)) => {
                    let _ = commands.send(Command::PickAttachments(scope, paths.into()));
                }
                Ok(None) => {}
                Err(error) => {
                    let _ = commands.send(Command::Notice(epoch, error.to_string()));
                }
            }
        }
    });
    ui.on_remove_file({
        let (state, commands) = (state.clone(), commands.clone());
        move |id, reply| {
            let state = state.lock().unwrap();
            if let Some(key) = state.view.selection.destination(reply) {
                let _ = commands.send(Command::RemoveAttachment(state.view.epoch, key, id.into()));
            }
        }
    });
    ui.on_download_file({
        let (state, commands, visibility) = (state.clone(), commands.clone(), visibility.clone());
        move |id| {
            let (epoch, selection, name) = {
                let state = state.lock().unwrap();
                let view = &state.view;
                let visible = view
                    .posts
                    .iter()
                    .chain(view.replies.iter())
                    .chain(&view.thread_parent);
                let file = visible
                    .flat_map(|post| &post.files)
                    .find(|file| file.id == id.as_str());
                let Some(file) = file else { return };
                (view.epoch, view.selection.clone(), file.name.clone())
            };
            let Some(key) = selection.destination(false) else {
                return;
            };
            *visibility.lock().unwrap() = None;
            let selected = media::save_file(&name);
            let state = state.lock().unwrap();
            if state.view.epoch != epoch || state.view.selection != selection {
                return;
            }
            match selected {
                Ok(Some(path)) => {
                    let _ = commands.send(Command::Download(epoch, key, id.into(), path));
                }
                Ok(None) => {}
                Err(error) => {
                    let _ = commands.send(Command::Notice(epoch, error.to_string()));
                }
            }
        }
    });
}

fn track_visibility(
    ui: &Postroom,
    state: &Ui,
    visibility: &Visibility,
    posting_visibility: &controller::posting_access::Visibility,
    #[cfg(target_os = "macos")] file_drop: media::FileDrop,
    #[cfg(target_os = "macos")] window_state: Rc<window_state::WindowState>,
    #[cfg(target_os = "macos")] shutdown: Rc<shutdown::Shutdown>,
) -> Timer {
    let occluded = Rc::new(Cell::new(false));
    ui.window().on_winit_window_event({
        #[cfg(target_os = "macos")]
        let window = ui.as_weak();
        let (occluded, visibility, posting_visibility) = (
            occluded.clone(),
            visibility.clone(),
            posting_visibility.clone(),
        );
        move |_window, event| {
            #[cfg(target_os = "macos")]
            shutdown.connect_quit_menu(&window);
            // AppKit can terminate the process without returning from ui.run().
            // winit closes native windows synchronously during termination.
            #[cfg(target_os = "macos")]
            if matches!(event, WindowEvent::Destroyed)
                && let Some(window) = window.upgrade()
            {
                shutdown.finish(&window);
            }
            #[cfg(target_os = "macos")]
            window_state.observe(_window, event);
            #[cfg(target_os = "macos")]
            file_drop.event(event);
            if let WindowEvent::Occluded(covered) = event {
                occluded.set(*covered);
            }
            // Discard the sample even if focus or visibility returns before
            // the next timer tick. The next sample must start a new dwell.
            if matches!(event, WindowEvent::Focused(_) | WindowEvent::Occluded(_)) {
                *visibility.lock().unwrap() = None;
                posting_visibility.clear();
            }
            EventResult::Propagate
        }
    });
    let timer = Timer::default();
    let weak = ui.as_weak();
    let (state, visibility, posting_visibility) = (
        state.clone(),
        visibility.clone(),
        posting_visibility.clone(),
    );
    timer.start(TimerMode::Repeated, Duration::from_millis(120), move || {
        let mut visible = visibility.lock().unwrap();
        let state = state.lock().unwrap();
        #[cfg(target_os = "linux")]
        if state.file_dialog.is_open() {
            posting_visibility.clear();
            *visible = None;
            return;
        }
        let ui = weak.upgrade().filter(|ui| {
            !occluded.get()
                && ui.window().is_visible()
                && !ui.window().is_minimized()
                && ui.window().with_winit_window(|window| window.has_focus()) == Some(true)
        });
        let (channel, reply, receipt) = ui.as_ref().map_or((false, false, false), |ui| {
            (
                ui.get_channel_posting_visible(),
                ui.get_reply_posting_visible(),
                channel_surface_visible(ui),
            )
        });
        let unobscured = (channel || reply || receipt) && native_unobscured();
        let now = Instant::now();
        if unobscured && (channel || reply) {
            posting_visibility.sample(
                controller::posting_access::Address::from_view(&state.view),
                channel,
                reply,
                now,
            );
        } else {
            posting_visibility.clear();
        }
        let eligible = receipt && unobscured;
        if !eligible || !state.view.signed_in || state.view.selection.room.is_none() {
            *visible = None;
            return;
        }
        let Some(latest) = state.view.posts.last().map(|post| &post.id) else {
            *visible = None;
            return;
        };
        let selection = &state.view.selection;
        match visible.as_mut() {
            Some(sample)
                if sample.matches(state.view.epoch, state.view.intent, selection, latest)
                    && sample.fresh(now) =>
            {
                sample.sampled = now
            }
            _ => {
                *visible = Some(VisibleRoom {
                    epoch: state.view.epoch,
                    intent: state.view.intent,
                    selection: selection.clone(),
                    latest_post: latest.clone(),
                    since: now,
                    sampled: now,
                })
            }
        }
    });
    timer
}

fn channel_surface_visible(ui: &Postroom) -> bool {
    ui.get_channel_readable()
}

#[cfg(target_os = "macos")]
fn native_unobscured() -> bool {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSWindowOcclusionState};
    let Some(main) = MainThreadMarker::new() else {
        return false;
    };
    let app = NSApplication::sharedApplication(main);
    app.isActive()
        && app.keyWindow().is_some_and(|window| {
            window.isVisible()
                && !window.isMiniaturized()
                && window.attachedSheet().is_none()
                && window
                    .occlusionState()
                    .contains(NSWindowOcclusionState::Visible)
        })
}

#[cfg(not(target_os = "macos"))]
fn native_unobscured() -> bool {
    true
}

// A delayed notification can leave navigation ahead of the controller. If
// access to the displayed room is revoked in that interval, publish only the
// still-authorized workspace shell. Do not expose any fallback room, draft or
// preview until navigation resolves. The next diff must start at this same
// empty selection, not at the hidden/revoked conversation.
fn workspace_after_revocation(
    visible: &Snapshot,
    view: &Snapshot,
    active_lost: bool,
    team_lost: bool,
) -> Snapshot {
    let mut safe = if active_lost {
        Snapshot {
            signed_in: visible.signed_in,
            epoch: visible.epoch,
            intent: visible.intent,
            account: visible.account.clone(),
            server: visible.server.clone(),
            status: view.status.clone(),
            error: "This conversation is no longer available.".into(),
            ..Default::default()
        }
    } else {
        visible.clone()
    };
    safe.membership_revision = view.membership_revision;
    safe.denied_rooms = Arc::clone(&view.denied_rooms);
    safe.post_access_online = view.post_access_online;
    safe.posting = Default::default();
    safe.channel_panel = Default::default();
    safe.draft_panel = Default::default();
    safe.teams = view.teams.clone();
    if team_lost {
        return safe;
    }
    // The incoming directory is authoritative only for its own team. A
    // different team's rooms must neither replace nor authorize visible rows.
    let allowed = (visible.selection.team == view.selection.team).then(|| {
        view.rooms
            .iter()
            .map(|room| room.id.as_str())
            .collect::<std::collections::HashSet<_>>()
    });
    let permitted = |id: &str| {
        !view.denied_rooms.contains_key(id) && allowed.as_ref().is_none_or(|ids| ids.contains(id))
    };
    if active_lost {
        safe.team = visible.team.clone();
        safe.selection.team = visible.selection.team.clone();
        safe.rooms = visible.rooms.clone();
        safe.favorites = visible.favorites.clone();
    }
    safe.rooms.retain(|room| permitted(&room.id));
    safe.favorites.retain(|id| permitted(id));
    safe
}

// Only a single, attributable membership loss can preserve the remaining
// file hits. A reconnect, another loss or a changed route retires the search.
fn exact_file_denial<'a>(old: &Snapshot, view: &'a Snapshot) -> Option<&'a str> {
    if view.epoch != old.epoch
        || !view.signed_in
        || !old.signed_in
        || !old.post_access_online
        || !view.post_access_online
        || view.selection.team != old.selection.team
        || view.intent != old.intent
        || view.post_revision != old.post_revision
        || view.membership_revision != old.membership_revision.wrapping_add(1)
    {
        return None;
    }
    let mut added = view
        .denied_rooms
        .iter()
        .filter(|(id, _)| !old.denied_rooms.contains_key(*id));
    let (room, team) = added.next()?;
    if added.next().is_some() || team != &view.selection.team {
        return None;
    }
    let kept: std::collections::HashSet<_> = view.rooms.iter().map(|row| &row.id).collect();
    old.rooms
        .iter()
        .all(|row| row.id == *room || kept.contains(&row.id))
        .then_some(room.as_str())
}

fn render(
    ui: &Postroom,
    state: &Ui,
    navigation: &Navigation,
    visibility: &Visibility,
    view: Arc<Snapshot>,
) {
    let mut current = state.lock().unwrap();
    let new_epoch = current.view.epoch != view.epoch;
    if view.epoch < current.view.epoch
        || (!new_epoch && view.membership_revision < current.view.membership_revision)
    {
        return;
    }
    let displayed = &current.view;
    let same_team = displayed.selection.team == view.selection.team;
    let team_removed = !new_epoch
        && !same_team
        && !displayed.selection.team.is_empty()
        && displayed
            .teams
            .iter()
            .any(|(id, _)| id == &displayed.selection.team)
        && !view
            .teams
            .iter()
            .any(|(id, _)| id == &displayed.selection.team);
    let membership_changed =
        team_removed || (!new_epoch && displayed.membership_revision != view.membership_revision);
    let editing_room_removed = team_removed
        || (!new_epoch
            && displayed.selection.room.as_ref().is_some_and(|selected| {
                view.denied_rooms.contains_key(selected)
                    || (same_team
                        && displayed.rooms.iter().any(|room| &room.id == selected)
                        && !view.rooms.iter().any(|room| &room.id == selected))
            }));
    let intent = navigation.load(Ordering::Acquire);
    let pending_navigation = !new_epoch && view.intent != intent;
    let close_reader = rich_body::reading::should_close(ui, displayed, &view, intent);
    let redact = pending_navigation
        && membership_changed
        && (editing_room_removed
            // Channel details are bound to the last confirmed membership,
            // even while a new route is loading and the room still exists.
            || displayed.channel_panel.page == controller::channel_directory::Page::Info
            || (same_team
                && room_membership::has_removed_room(&displayed.rooms, &view.rooms, |room| {
                    &room.id
                }))
            || (!view.denied_rooms.is_empty()
                && displayed
                    .rooms
                    .iter()
                    .any(|room| view.denied_rooms.contains_key(&room.id))));
    if pending_navigation && !redact {
        drop(current);
        forward::retire_pending(ui, state, &view, intent);
        suspend_search_return(ui);
        sidebar_categories::close(ui);
        let preview = ui.global::<MediaPreview>();
        if !preview.get_file().is_empty() {
            preview.invoke_close(false);
        }
        // A newer navigation does not supersede an access revocation.
        if membership_changed || editing_room_removed {
            #[cfg(target_os = "macos")]
            ui.invoke_cancel_file_drop();
            composer::invalidate_access(ui);
            ui.invoke_close_quick_switch();
            drafts_panel::invalidate_access(ui);
            // Do not refresh against a route that has already been superseded.
            // Retire the visible list and its queued page before returning.
            ADDONS.with(|addons| {
                if let Some(addons) = addons.borrow().as_ref() {
                    addons.threads.retire_list();
                }
            });
            ui.global::<PostActions>().invoke_membership_changed(
                editing_room_removed,
                view.post_access_online,
                "".into(),
            );
        }
        return;
    }
    let view = if redact {
        Arc::new(workspace_after_revocation(
            &current.view,
            &view,
            editing_room_removed,
            team_removed,
        ))
    } else {
        view
    };
    if new_epoch {
        current.pending.clear();
        current.positions.clear();
        current.anchors.clear();
        current.navigation_history = navigation_history::History::default();
    }
    let history_restore = current.observe_history(
        &view,
        ui.window()
            .size()
            .to_logical(ui.window().scale_factor())
            .width,
        !pending_navigation,
    );
    current.edit = current.edit.max(view.draft.edit).max(view.reply_draft.edit);
    let compose = current.draft_text(&view, false);
    let reply = current.draft_text(&view, true);
    let old = std::mem::replace(&mut current.view, Arc::clone(&view));
    drop(current);
    let focus_forward_editor = forward::take_prepared(ui, state, &view, intent);
    if new_epoch {
        ui.global::<NavigationHistory>()
            .set_restore(HistoryRestore::default());
    } else if old.intent != view.intent || old.selection != view.selection {
        navigation_history::clear_focus_request(ui);
    }
    if close_reader {
        rich_body::reading::close(ui);
    }
    // A redacted snapshot can reach here while the jump is still in
    // flight. A fast jump might instead finish before any interim snapshot.
    if pending_navigation || old.intent != view.intent {
        suspend_search_return(ui);
    }
    if !pending_navigation {
        ui.global::<PostActions>().set_opening_original(false);
    }
    let room_removed =
        !new_epoch && room_membership::has_removed_room(&old.rooms, &view.rooms, |room| &room.id);
    #[cfg(target_os = "macos")]
    if new_epoch
        || membership_changed
        || room_removed
        || !view.signed_in
        || (old.post_access_online && !view.post_access_online)
        || old.selection != view.selection
        || old.intent != view.intent
    {
        ui.invoke_cancel_file_drop();
    }
    if redact {
        drafts_panel::invalidate_access(ui);
        ADDONS.with(|addons| {
            if let Some(addons) = addons.borrow().as_ref() {
                addons.threads.retire_list();
            }
        });
    }
    drafts_panel::render(ui, &view.draft_panel, &old.draft_panel);
    if new_epoch
        || membership_changed
        || room_removed
        || !view.signed_in
        || old.selection.team != view.selection.team
    {
        if view.signed_in || old.signed_in {
            composer::invalidate_access(ui);
        }
        ui.invoke_close_quick_switch();
    }
    if membership_changed || room_removed {
        let exact = if !pending_navigation && ui.global::<PostActions>().get_file_mode() {
            exact_file_denial(&old, &view)
        } else {
            None
        };
        ui.global::<PostActions>().invoke_membership_changed(
            editing_room_removed,
            view.post_access_online,
            exact.unwrap_or_default().into(),
        );
    }
    let preview = ui.global::<MediaPreview>();
    if !preview.get_file().is_empty() {
        if new_epoch
            || !view.signed_in
            || membership_changed
            || room_removed
            || (!preview.get_post().is_empty()
                && old.visible_post_revision != view.visible_post_revision)
            || old.selection != view.selection
            || old.intent != view.intent
        {
            preview.invoke_close(false);
        } else {
            media::sync_preview(ui, &view);
        }
    }
    if new_epoch || old.selection != view.selection || old.intent != view.intent {
        *visibility.lock().unwrap() = None;
    }
    if new_epoch {
        ui.set_unread_only(false);
        ui.set_mentions_only(false);
        ui.set_activity_only(false);
        ui.set_activity_rooms(ModelRc::default());
        ui.set_room_query("".into());
        ADDONS.with(|addons| {
            if let Some(addons) = addons.borrow().as_ref() {
                addons.actions.reset();
                addons.threads.reset();
                addons.reactions.reset();
            }
        });
    }

    if new_epoch || old.signed_in != view.signed_in {
        ui.global::<Availability>().invoke_close();
        ui.global::<ComposerTools>().invoke_return_session_changed();
    }
    ui.set_signed_in(view.signed_in);
    ui.set_reader_access(view.post_access_online);
    channel_directory::render(ui, &view, &old);
    sidebar_categories::render(ui, &view, &old, pending_navigation);
    ui.set_busy(view.busy);
    ui.set_history_visible(view.history_visible);
    ui.set_history_loading(view.history_loading);
    ui.set_history_can_load(view.history_can_load);
    ui.set_history_label(view.history_label.as_str().into());
    ui.set_mfa_required(view.mfa_required);
    ui.set_account_label(view.account.as_str().into());
    if !view.server.is_empty() && view.server != old.server {
        ui.set_server_address(view.server.as_str().into());
    }
    ui.set_team_label(view.team.as_str().into());
    ui.set_channel_name(view.channel.as_str().into());
    ui.set_status_text(view.status.as_str().into());
    ui.set_error_text(view.error.as_str().into());
    posting_access::render(ui, &view, &old);
    ui.set_selected_team(view.selection.team.as_str().into());
    ui.set_selected_room(view.selection.room.as_deref().unwrap_or_default().into());
    ui.set_can_favorite(view.can_favorite);
    ui.set_selected_favorite(view.selected_favorite);
    ui.set_favorite_pending(view.favorite_pending);
    ui.set_thread_root(view.selection.root.as_deref().unwrap_or_default().into());
    if ui.get_draft().as_str() != compose {
        ui.set_draft(compose.into());
    }
    if ui.get_reply_draft().as_str() != reply {
        ui.set_reply_draft(reply.into());
    }
    if view.draft_files != old.draft_files {
        ui.set_draft_files(media::rows(&view.draft_files));
    }
    if view.reply_files != old.reply_files {
        ui.set_reply_files(media::rows(&view.reply_files));
    }
    ui.set_draft_uploading(view.draft_uploading);
    ui.set_reply_uploading(view.reply_uploading);
    let upload = |status: &Option<controller::UploadStatus>| {
        status
            .as_ref()
            .map(|status| UploadProgress {
                batch: status.batch.to_string().into(),
                filename: status.name.as_str().into(),
                position: status.position as i32,
                total: status.total as i32,
            })
            .unwrap_or_default()
    };
    if view.draft_upload != old.draft_upload {
        ui.set_draft_upload(upload(&view.draft_upload));
    }
    if view.reply_upload != old.reply_upload {
        ui.set_reply_upload(upload(&view.reply_upload));
    }
    if view.cancelled_upload != old.cancelled_upload {
        ui.set_cancelled_upload(
            view.cancelled_upload
                .map(|batch| batch.to_string().into())
                .unwrap_or_default(),
        );
    }
    ui.set_channel_delivery(view.channel_delivery.clone());
    ui.set_thread_delivery(view.thread_delivery.clone());
    if view.thread_parent != old.thread_parent {
        ui.set_thread_parent(
            view.thread_parent
                .as_ref()
                .map(post_row)
                .unwrap_or_default(),
        );
    }
    update_rows(ui.get_teams(), &old.teams, &view.teams, |team| TeamRow {
        id: team.0.as_str().into(),
        name: team.1.as_str().into(),
    });
    update_sidebar_rooms(ui, &old, &view);
    update_posts(
        ui.get_posts(),
        &old.posts,
        &view.posts,
        new_epoch || view.selection.room != old.selection.room,
    );
    update_posts(
        ui.get_replies(),
        &old.replies,
        &view.replies,
        new_epoch
            || view.selection.room != old.selection.room
            || view.selection.root != old.selection.root,
    );
    forward::render(ui, state, &old, &view, intent);
    if focus_forward_editor {
        ui.invoke_focus_forward_editor();
    }
    // Live revocation can arrive before the directory reflects the removal.
    if membership_changed
        || (!new_epoch
            && !old
                .rooms
                .iter()
                .map(|r| &r.id)
                .eq(view.rooms.iter().map(|r| &r.id)))
    {
        ADDONS.with(|addons| {
            if let Some(addons) = addons.borrow().as_ref() {
                addons.threads.invalidate_membership();
            }
        });
    }
    if !new_epoch && !membership_changed && !room_removed && old.post_revision != view.post_revision
    {
        ADDONS.with(|addons| {
            if let Some(addons) = addons.borrow().as_ref() {
                addons.actions.invalidate_live();
            }
        });
    }
    if !new_epoch && old.thread_revision != view.thread_revision {
        ADDONS.with(|addons| {
            if let Some(addons) = addons.borrow().as_ref() {
                addons.threads.invalidate_live();
            }
        });
    }
    if view.posts != old.posts
        || view.replies != old.replies
        || view.thread_parent != old.thread_parent
        || new_epoch
    {
        let reactions = view
            .posts
            .iter()
            .chain(&view.replies)
            .chain(&view.thread_parent)
            .map(|post| (post.id.clone(), post.reactions.clone()));
        ADDONS.with(|addons| {
            if let Some(addons) = addons.borrow().as_ref() {
                addons.reactions.show_posts(reactions);
            }
        });
    }
    navigation_history::update_controls(ui, state, history_restore);
}

fn post_row(post: &PostLine) -> PostRow {
    PostRow {
        id: post.id.as_str().into(),
        author: post.author.as_str().into(),
        body: post.body.as_str().into(),
        formatted: rich_body::format(&post.body),
        files: media::rows(&post.files),
        month: post.time.month.into(),
        day: post.time.day.into(),
        time: if post.time.month == 0 {
            Default::default()
        } else {
            format!("{:02}:{:02}", post.time.hour, post.time.minute).into()
        },
        initials: post.initials.as_str().into(),
        replies: post.replies,
        mine: post.mine,
        pinned: post.pinned,
        edited: post.edited,
        system: post.system,
    }
}

fn update_rows<I: PartialEq, T: Clone + 'static>(
    model: ModelRc<T>,
    old: &[I],
    new: &[I],
    row: impl Fn(&I) -> T,
) {
    if old == new {
        return;
    }
    let Some(model) = model.as_any().downcast_ref::<VecModel<T>>() else {
        return;
    };
    for (index, (before, after)) in old.iter().zip(new).enumerate() {
        if before != after {
            model.set_row_data(index, row(after));
        }
    }
    for index in (new.len()..old.len()).rev() {
        model.remove(index);
    }
    for added in new.iter().skip(old.len()) {
        model.push(row(added));
    }
}

fn update_sidebar_rooms(ui: &Postroom, old: &Snapshot, view: &Snapshot) {
    if ui.get_activity_only()
        && (old.rooms != view.rooms
            || old.favorites != view.favorites
            || old.selection.room != view.selection.room
            || old.denied_rooms != view.denied_rooms)
    {
        update_activity_rooms(ui, view, chrono::Utc::now().timestamp_millis());
    }
    let counters = if old.favorites == view.favorites {
        sidebar_counter_change(&old.rooms, &view.rooms)
    } else {
        Err(())
    };
    if matches!(counters, Ok(None)) && old.selection.room == view.selection.room {
        return;
    }
    let rooms = ui.get_rooms();
    if let Ok(counters) = counters
        && let Some(model) = rooms.as_any().downcast_ref::<VecModel<RoomRow>>()
        && model.row_count() == view.rooms.len()
    {
        update_sidebar_selection_and_counters(
            model,
            old.selection.room.as_deref(),
            view.selection.room.as_deref(),
            counters,
        );
        return;
    }
    update_rows(rooms, &sidebar_rows(old), &sidebar_rows(view), Clone::clone);
    post_actions::refresh_result_rooms(ui);
}

fn sidebar_counter_change<'a>(
    old: &[controller::RoomLine],
    new: &'a [controller::RoomLine],
) -> Result<Option<&'a controller::RoomLine>, ()> {
    if old.len() != new.len() {
        return Err(());
    }
    let mut counters = None;
    for (before, after) in old.iter().zip(new) {
        if before == after {
            continue;
        }
        if before.id != after.id
            || before.name != after.name
            || before.detail != after.detail
            || before.direct != after.direct
        {
            return Err(());
        }
        if before.unread != after.unread || before.mentions != after.mentions {
            if counters.is_some() {
                return Err(());
            }
            counters = Some(after);
        }
    }
    // A counter change must identify one row even when the directory has
    // duplicate IDs. Let the positional projection handle ambiguous changes.
    if let Some(changed) = counters
        && new
            .iter()
            .filter(|room| room.id == changed.id)
            .nth(1)
            .is_some()
    {
        return Err(());
    }
    Ok(counters)
}

fn update_sidebar_selection_and_counters(
    model: &VecModel<RoomRow>,
    was_selected: Option<&str>,
    selected: Option<&str>,
    counters: Option<&controller::RoomLine>,
) {
    // The existing model supplies the stable Favorites order. Emit changes in
    // index order so the sidebar and Quick Switch keep their filtered delegates.
    for index in 0..model.row_count() {
        let Some(mut row) = model.row_data(index) else {
            continue;
        };
        let id = row.id.as_str();
        let is_selected = selected == Some(id);
        let changed = counters.filter(|room| room.id == id);
        if is_selected != (was_selected == Some(id)) || changed.is_some() {
            row.selected = is_selected;
            if let Some(room) = changed {
                row.unread = room.unread;
                row.mentions = room.mentions;
            }
            model.set_row_data(index, row);
            if selected == was_selected {
                // Only a single counter row can change with stable selection.
                break;
            }
        }
    }
}

fn sidebar_rows(view: &Snapshot) -> Vec<RoomRow> {
    let ranks: std::collections::HashMap<_, _> = view
        .favorites
        .iter()
        .enumerate()
        .map(|(index, id)| (id.as_str(), index))
        .collect();
    let mut rooms: Vec<_> = view.rooms.iter().collect();
    rooms.sort_by_key(|room| ranks.get(room.id.as_str()).copied().unwrap_or(usize::MAX));
    rooms
        .into_iter()
        .map(|room| sidebar_row(room, ranks.contains_key(room.id.as_str()), view))
        .collect()
}

fn sidebar_row(room: &controller::RoomLine, favorite: bool, view: &Snapshot) -> RoomRow {
    RoomRow {
        id: room.id.as_str().into(),
        name: room.name.as_str().into(),
        detail: room.detail.as_str().into(),
        unread: room.unread,
        mentions: room.mentions,
        direct: room.direct,
        favorite,
        selected: view.selection.room.as_ref() == Some(&room.id),
    }
}

fn wire_sidebar_activity(ui: &Postroom, state: &Ui) {
    let weak = ui.as_weak();
    let state = state.clone();
    ui.on_refresh_activity(move || {
        if let Some(ui) = weak.upgrade() {
            if ui.get_activity_only() {
                let view = Arc::clone(&state.lock().unwrap().view);
                update_activity_rooms(&ui, &view, chrono::Utc::now().timestamp_millis());
            } else {
                ui.set_activity_rooms(ModelRc::default());
            }
        }
    });
}

fn update_activity_rooms(ui: &Postroom, view: &Snapshot, now: i64) {
    use sidebar_filter::{ActivityRoom, activity_order};

    let favorites: std::collections::HashSet<_> =
        view.favorites.iter().map(String::as_str).collect();
    let candidates: Vec<_> = view
        .rooms
        .iter()
        .filter(|room| !view.denied_rooms.contains_key(&room.id))
        .collect();
    let ordered = activity_order(
        candidates.iter().map(|room| ActivityRoom {
            id: &room.id,
            last_post_at: room.last_post_at,
            favorite: favorites.contains(room.id.as_str()),
            selected: view.selection.room.as_ref() == Some(&room.id),
        }),
        now,
    );
    let rows: Vec<_> = ordered
        .into_iter()
        .map(|index| {
            let room = candidates[index];
            sidebar_row(room, favorites.contains(room.id.as_str()), view)
        })
        .collect();
    let model = ui.get_activity_rooms();
    if model.as_any().is::<VecModel<RoomRow>>() {
        let old: Vec<_> = model.iter().collect();
        update_rows(model, &old, &rows, Clone::clone);
    } else {
        ui.set_activity_rooms(ModelRc::new(VecModel::from(rows)));
    }
}

fn filter_rooms(
    rooms: ModelRc<RoomRow>,
    unread_only: bool,
    mentions_only: bool,
    query: slint::SharedString,
) -> ModelRc<RoomRow> {
    use sidebar_filter::RoomFilter;
    let mode = if mentions_only {
        RoomFilter::Mentions
    } else if unread_only {
        RoomFilter::Unread
    } else {
        RoomFilter::All
    };
    ModelRc::new(FilterModel::new(rooms, move |room: &RoomRow| {
        sidebar_filter::matches_room(
            &room.name,
            room.unread,
            room.mentions,
            mode,
            room.selected,
            &query,
        )
    }))
}

fn find_post_row(rows: ModelRc<PostRow>, id: slint::SharedString) -> i32 {
    rows.iter()
        .position(|row| row.id == id)
        .and_then(|index| i32::try_from(index).ok())
        .unwrap_or(-1)
}

fn update_posts(model: ModelRc<PostRow>, old: &[PostLine], new: &[PostLine], switched: bool) {
    let Some(rows) = model.as_any().downcast_ref::<VecModel<PostRow>>() else {
        return;
    };
    if switched {
        rows.set_vec(new.iter().map(post_row).collect::<Vec<_>>());
        return;
    }
    // History pages prepend without replacing the surviving native rows.
    // The ListView then resolves the remembered post ID at its new index.
    if let Some(first) = old.first()
        && let Some(prefix) = new.iter().position(|row| row.id == first.id)
        && prefix > 0
        && old.iter().zip(&new[prefix..]).all(|(a, b)| a.id == b.id)
        && new.len() >= prefix + old.len()
    {
        for (index, added) in new.iter().take(prefix).enumerate() {
            rows.insert(index, post_row(added));
        }
        for (index, (left, right)) in old.iter().zip(&new[prefix..]).enumerate() {
            if left != right {
                rows.set_row_data(index + prefix, post_row(right));
            }
        }
        for added in new.iter().skip(prefix + old.len()) {
            rows.push(post_row(added));
        }
        return;
    }
    // A rolling server page can lose its oldest row while appending a new
    // one. Keep the surviving rows and deliver individual model notifications.
    if let Some(first) = new.first()
        && let Some(start) = old.iter().position(|row| row.id == first.id)
        && start > 0
        && old[start..]
            .iter()
            .zip(new)
            .all(|(left, right)| left.id == right.id)
    {
        for _ in 0..start {
            rows.remove(0);
        }
        update_rows(model, &old[start..], new, post_row);
    } else {
        update_rows(model, old, new, post_row);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod access_loss;

    #[test]
    fn sparse_sidebar_updates_match_sorted_projection() {
        let mut old = Snapshot {
            rooms: [("a", "Alpha"), ("b", "Beta"), ("a", "Second alpha")]
                .into_iter()
                .map(|(id, name)| controller::RoomLine {
                    id: id.into(),
                    name: name.into(),
                    detail: String::new(),
                    unread: 2,
                    mentions: 1,
                    last_post_at: 0,
                    direct: false,
                })
                .collect(),
            favorites: vec!["b".into(), "a".into(), "b".into()],
            ..Snapshot::default()
        };
        old.selection.room = Some("a".into());
        for (selection, counter_change) in [("b", false), ("a", true), ("b", true)] {
            let mut view = old.clone();
            view.selection.room = Some(selection.into());
            if counter_change {
                view.rooms[1].unread = 0;
                view.rooms[1].mentions = 0;
            }
            let counters = sidebar_counter_change(&old.rooms, &view.rooms).unwrap();
            let model = VecModel::from(sidebar_rows(&old));
            update_sidebar_selection_and_counters(
                &model,
                old.selection.room.as_deref(),
                view.selection.room.as_deref(),
                counters,
            );
            assert_eq!(model.iter().collect::<Vec<_>>(), sidebar_rows(&view));
        }

        let mut view = old.clone();
        view.rooms[0].last_post_at = 100;
        view.rooms[1].last_post_at = 200;
        assert!(matches!(
            sidebar_counter_change(&old.rooms, &view.rooms),
            Ok(None)
        ));
        view.rooms[1].unread = 0;
        assert_eq!(
            sidebar_counter_change(&old.rooms, &view.rooms)
                .unwrap()
                .map(|row| row.id.as_str()),
            Some("b")
        );

        let mut view = old.clone();
        view.rooms[0].unread = 0;
        assert!(sidebar_counter_change(&old.rooms, &view.rooms).is_err());
        view = old.clone();
        view.rooms.swap(0, 2);
        assert!(sidebar_counter_change(&old.rooms, &view.rooms).is_err());
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered workspace menu controls"]
    fn workspace_menu_dispatches_before_its_buttons_are_destroyed() {
        use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
        use slint::platform::PointerEventButton;

        assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.window().set_size(slint::PhysicalSize::new(670, 640));
        ui.set_signed_in(true);
        ui.set_selected_team("team".into());
        ui.set_selected_room("channel".into());
        ui.set_account_label("Fixture".into());
        let log = Rc::new(RefCell::new(Vec::new()));
        let browser = log.clone();
        ui.on_open_web_workspace(move || browser.borrow_mut().push("browser"));
        let refresh = log.clone();
        ui.on_refresh(move || refresh.borrow_mut().push("refresh"));
        let pinned = log.clone();
        ui.global::<PostActions>()
            .on_show_pinned(move || pinned.borrow_mut().push("pinned"));
        ui.show().unwrap();
        let click = |label: &str| {
            mock_elapsed_time(Duration::from_millis(32));
            ElementHandle::find_by_accessible_label(&ui, label)
                .find(|item| item.accessible_role() == Some(AccessibleRole::Button))
                .unwrap_or_else(|| panic!("missing button {label}"))
                .mock_single_click(PointerEventButton::Left);
        };
        for action in [
            "Open Mattermost in browser",
            "Refresh conversations",
            "Pinned messages",
        ] {
            click("Workspace menu");
            click(action);
        }
        assert_eq!(log.borrow().as_slice(), ["browser", "refresh", "pinned"]);
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered workspace controls"]
    fn workspace_menu_dispatches_sign_out() {
        use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
        use slint::platform::PointerEventButton;
        use std::{cell::Cell, rc::Rc, time::Duration};

        assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
        i_slint_backend_testing::init_no_event_loop();
        for (width, height) in [(1180, 790), (640, 500)] {
            let ui = Postroom::new().unwrap();
            ui.global::<ChannelDirectory>().set_info_available(true);
            ui.window()
                .set_size(slint::PhysicalSize::new(width, height));
            ui.set_signed_in(true);
            ui.set_supports_notifications(true);
            ui.set_account_label("Fixture account".into());
            ui.set_selected_room("fixture-room".into());
            let requests = Rc::new(Cell::new(0));
            let callback = requests.clone();
            ui.on_sign_out(move || callback.set(callback.get() + 1));
            ui.show().unwrap();

            let button = |label| {
                ElementHandle::find_by_accessible_label(&ui, label)
                    .find(|item| item.accessible_role() == Some(AccessibleRole::Button))
                    .unwrap_or_else(|| panic!("Missing button {label}"))
            };
            mock_elapsed_time(Duration::from_millis(32));
            let opener = button("Workspace menu");
            let popup_top = opener.absolute_position().y + opener.size().height + 5.0;
            opener.mock_single_click(PointerEventButton::Left);
            mock_elapsed_time(Duration::from_millis(32));
            let sign_out = button("Sign out");
            // The test backend gives positions inside the popup window.
            // Count the toolbar offset and require the full bottom padding.
            let bottom = popup_top + sign_out.absolute_position().y + sign_out.size().height;
            assert!(
                bottom + 8.0 <= height as f32,
                "Sign out extends to {bottom}, window height is {height}"
            );
            sign_out.mock_single_click(PointerEventButton::Left);
            mock_elapsed_time(Duration::from_millis(32));
            assert_eq!(requests.get(), 1);
            assert_eq!(
                ElementHandle::find_by_accessible_label(&ui, "Sign out").count(),
                0
            );
        }
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for menu labels and focus"]
    fn workspace_menu_arrows_skip_hidden_and_unavailable_actions() {
        use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
        use slint::platform::{Key, PointerEventButton, WindowEvent};
        use std::time::Duration;

        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.window().set_size(slint::PhysicalSize::new(640, 500));
        ui.set_signed_in(true);
        ui.set_selected_team("team".into());
        ui.set_selected_room("room".into());
        ui.set_account_label("Fixture account".into());
        ui.set_supports_notifications(true);
        ui.global::<ChannelDirectory>().set_info_available(true);
        ui.set_draft("Unsent".into());
        ui.show().unwrap();
        ui.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        let tick = || mock_elapsed_time(Duration::from_millis(32));
        tick();
        let open = || {
            ElementHandle::find_by_accessible_label(&ui, "Workspace menu")
                .find(|item| item.accessible_role() == Some(AccessibleRole::Button))
                .unwrap()
                .mock_single_click(PointerEventButton::Left);
            tick();
        };
        let focused_item = || {
            i_slint_core::window::WindowInner::from_pub(ui.window())
                .focus_item
                .borrow()
                .upgrade()
                .expect("a visible control should hold focus")
        };
        let focus_label = || {
            focused_item()
                .accessible_string_property(
                    i_slint_core::accessibility::AccessibleStringProperty::Label,
                )
                .unwrap_or_default()
        };
        let press = |key: Key| {
            let text: slint::SharedString = key.into();
            ui.window()
                .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            tick();
            ui.window()
                .dispatch_event(WindowEvent::KeyReleased { text });
            tick();
        };
        // Accessibility activation does not require a preceding mouse press.
        ElementHandle::find_by_accessible_label(&ui, "Message")
            .find(|element| element.accessible_role() == Some(AccessibleRole::TextInput))
            .unwrap()
            .mock_single_click(PointerEventButton::Left);
        tick();
        assert_eq!(focus_label(), "Message");
        ElementHandle::find_by_accessible_label(&ui, "Workspace menu")
            .find(|element| element.accessible_role() == Some(AccessibleRole::Button))
            .unwrap()
            .invoke_accessible_default_action();
        tick();
        assert_eq!(focus_label(), "Drafts");
        press(Key::Escape);
        assert_eq!(focus_label(), "Workspace menu");
        open();
        assert_eq!(focus_label(), "Drafts");
        for label in [
            "Members",
            "Channel info",
            "Switch conversation",
            "Open Mattermost in browser",
            "Channel categories",
            "Pinned messages",
            "Refresh conversations",
            "Notifications…",
            "Appearance…",
            "Sign out",
            "Change availability for Fixture account",
            "Drafts",
        ] {
            press(Key::DownArrow);
            assert_eq!(focus_label(), label);
        }
        press(Key::UpArrow);
        assert_eq!(focus_label(), "Change availability for Fixture account");
        press(Key::UpArrow);
        assert_eq!(focus_label(), "Sign out");
        press(Key::Escape);
        assert_eq!(focus_label(), "Workspace menu");
        ui.set_supports_notifications(false);
        ui.global::<ChannelDirectory>().set_info_available(false);
        ui.set_selected_room("".into());
        ui.set_busy(true);
        tick();
        open();
        assert_eq!(focus_label(), "Drafts");
        press(Key::DownArrow);
        assert_eq!(focus_label(), "Open Mattermost in browser");
        press(Key::DownArrow);
        assert_eq!(focus_label(), "Appearance…");
        press(Key::UpArrow);
        assert_eq!(focus_label(), "Open Mattermost in browser");
        press(Key::Escape);
        assert_eq!(focus_label(), "Workspace menu");
        assert_eq!(ui.get_draft(), "Unsent");
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for the timestamp of a visible message"]
    fn changing_language_relabels_visible_post_time_without_replacing_the_row() {
        use i_slint_backend_testing::{ElementHandle, mock_elapsed_time};
        use std::time::Duration;
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        let mut line = post("local-time");
        line.time = controller::PostTime {
            month: 12,
            day: 5,
            hour: 9,
            minute: 4,
        };
        line.body = "Body".into();
        line.author = "Fixture".into();
        let row = post_row(&line);
        ui.window().set_size(slint::PhysicalSize::new(1180, 790));
        ui.set_signed_in(true);
        ui.set_selected_room("fixture".into());
        ui.set_posts(ModelRc::new(VecModel::from(vec![row])));
        ui.show().unwrap();
        let label = |language, expected| {
            slint::select_bundled_translation(language).unwrap();
            mock_elapsed_time(Duration::from_millis(100));
            assert!(
                ElementHandle::find_by_accessible_label(&ui, expected)
                    .next()
                    .is_some(),
                "missing {expected}"
            );
        };
        label("en", "Fixture Dec 5, 09:04");
        label("ru", "Fixture 5 дек., 09:04");
        label("en", "Fixture Dec 5, 09:04");
    }

    fn post(id: &str) -> PostLine {
        PostLine {
            id: id.into(),
            author: String::new(),
            body: String::new(),
            time: Default::default(),
            initials: String::new(),
            replies: 0,
            mine: false,
            pinned: false,
            edited: false,
            system: false,
            files: vec![],
            reactions: vec![],
        }
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered timeline controls"]
    fn rolling_live_page_follows_latest_after_switch_and_preserves_reading_position() {
        use i_slint_backend_testing::{ElementHandle, init_no_event_loop, mock_elapsed_time};
        use slint::{LogicalPosition, platform::WindowEvent};
        use std::time::Duration;

        assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
        init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.set_posts(ModelRc::new(VecModel::<PostRow>::default()));
        ui.on_find_post_row(find_post_row);
        let state = Ui::default();
        let navigation = Navigation::default();
        let visibility = Visibility::default();
        let view = state.clone();
        ui.on_save_reading_position(move |room, offset| {
            view.lock().unwrap().positions.insert(room.into(), offset);
        });
        let view = state.clone();
        ui.on_restore_reading_position(move |room| {
            view.lock()
                .unwrap()
                .positions
                .get(room.as_str())
                .copied()
                .unwrap_or_default()
        });
        let view = state.clone();
        ui.on_remember_reading_anchor(move |room, anchor| {
            view.lock().unwrap().remember_anchor(room.into(), anchor);
        });
        let view = state.clone();
        ui.on_recall_reading_anchor(move |room| view.lock().unwrap().recall_anchor(room.as_str()));
        ui.window().set_size(slint::PhysicalSize::new(1180, 790));
        ui.show().unwrap();

        let rendered = |id: &str| {
            ElementHandle::find_by_accessible_label(&ui, id)
                .next()
                .is_some()
        };
        let page = |room: &str, start: usize| {
            (start..start + 60)
                .map(|index| {
                    let label = format!("{room} message {index}");
                    let mut row = post(&label);
                    row.author = "Fixture".into();
                    row.body = label;
                    row
                })
                .collect()
        };
        let show = |room: &str, start: usize, intent| {
            let mut snap = Snapshot {
                epoch: 1,
                intent,
                signed_in: true,
                history_visible: true,
                history_label: "Load older posts".into(),
                history_can_load: true,
                error: "Signed in for this session. The sign-in could not be saved.".into(),
                channel: room.into(),
                posts: page(room, start),
                ..Snapshot::default()
            };
            snap.selection.room(Some(room.into()));
            navigation.store(intent, std::sync::atomic::Ordering::Release);
            render(&ui, &state, &navigation, &visibility, snap.into());
            for _ in 0..12 {
                mock_elapsed_time(Duration::from_millis(35));
                let _ = ui.get_channel_reading_offset();
            }
        };

        show("A", 0, 1);
        show("B", 0, 2);
        assert!(ui.get_channel_readable());
        assert!(rendered("B message 59"));
        show("B", 1, 2);
        assert_eq!(ui.get_posts().row_data(59).unwrap().id, "B message 60");
        assert!(
            ui.get_channel_readable(),
            "a live rolling page must stay at the bottom"
        );
        assert!(
            rendered("B message 60"),
            "the new tail must be mounted without leaving B"
        );
        assert!(!rendered("A message 59"));

        ui.window().dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(850., 570.),
            delta_x: 0.,
            delta_y: 1200.,
        });
        for _ in 0..12 {
            mock_elapsed_time(Duration::from_millis(35));
            let _ = ui.get_channel_reading_offset();
        }
        let anchor = state.lock().unwrap().recall_anchor("B");
        assert!(
            !anchor.post_id.is_empty(),
            "the scroll must store an older post anchor"
        );
        assert!(rendered(anchor.post_id.as_str()));
        show("B", 2, 2);
        assert!(!ui.get_channel_readable());
        assert!(!rendered("B message 61"));
        assert!(
            rendered(anchor.post_id.as_str()),
            "the same older post stays mounted"
        );
        show("A", 0, 3);
        assert!(
            ui.get_channel_readable(),
            "B's saved reading position must not affect A"
        );
        assert!(rendered("A message 59"));
        assert!(!rendered(anchor.post_id.as_str()));
    }

    #[test]
    fn reading_anchor_follows_post_identity_after_prepend_and_isolates_thread_and_room() {
        let mut view = Snapshot {
            posts: vec![post("root")],
            replies: vec![post("reply")],
            ..Snapshot::default()
        };
        view.selection.room(Some("room".into()));
        view.selection.thread(Some("root".into()));
        let mut state = UiState {
            view: view.into(),
            ..UiState::default()
        };
        state.remember_anchor(
            "room".into(),
            ReadingAnchor {
                post_id: "root".into(),
                row: 0,
                relative_y: 12.0,
            },
        );
        state.remember_anchor(
            "thread:root".into(),
            ReadingAnchor {
                post_id: "reply".into(),
                row: 0,
                relative_y: 6.0,
            },
        );

        Arc::make_mut(&mut state.view)
            .posts
            .insert(0, post("older"));
        let root = state.recall_anchor("room");
        assert_eq!((root.row, root.relative_y), (1, 12.0));
        let reply = state.recall_anchor("thread:root");
        assert_eq!((reply.row, reply.relative_y), (0, 6.0));

        Arc::make_mut(&mut state.view)
            .posts
            .retain(|post| post.id != "root");
        assert_eq!(state.recall_anchor("room").row, -1);
        state.remember_anchor("thread:root".into(), ReadingAnchor::default());
        assert!(state.recall_anchor("thread:root").post_id.is_empty());
        assert_eq!(state.recall_anchor("room").post_id.as_str(), "root");
    }
}
