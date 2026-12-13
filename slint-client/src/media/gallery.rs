use super::{draft_preview, gif, previewable, raster};
use crate::{
    MediaPreview, Postroom, Ui,
    controller::{ClientSlot, Navigation, PostLine, Snapshot},
    workspace::Selection,
};
use mm_client::{Client, FileInfo};
use slint::{ComponentHandle, SharedString};
use std::{
    cell::RefCell,
    collections::HashSet,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

fn published_image(file: &FileInfo) -> bool {
    previewable(file) || gif::is_gif(file)
}

fn posts(view: &Snapshot) -> impl Iterator<Item = &PostLine> {
    view.posts
        .iter()
        .chain(view.replies.iter())
        .chain(&view.thread_parent)
}

pub(crate) fn owning_post(view: &Snapshot, file: &str) -> Option<String> {
    let mut matches = posts(view).filter(|post| {
        post.files
            .iter()
            .any(|item| item.id == file && published_image(item))
    });
    let first = matches.next()?;
    // The same root can appear in the channel and thread models, but a file
    // with an ambiguous owner must not turn into a multi-message gallery.
    matches
        .all(|post| post.id == first.id)
        .then(|| first.id.clone())
}

fn images<'a>(view: &'a Snapshot, post: &str) -> Option<Vec<&'a FileInfo>> {
    let row = posts(view).find(|row| row.id == post)?;
    let mut seen = HashSet::new();
    Some(
        row.files
            .iter()
            .filter(|file| {
                published_image(file) && !file.id.is_empty() && seen.insert(file.id.as_str())
            })
            .collect(),
    )
}

fn position(files: &[&FileInfo], file: &str) -> Option<usize> {
    files.iter().position(|candidate| candidate.id == file)
}

fn adjacent(position: usize, count: usize, step: i32) -> Option<usize> {
    match step {
        -1 => position.checked_sub(1),
        1 => position.checked_add(1).filter(|next| *next < count),
        _ => None,
    }
}

#[derive(Clone)]
enum Origin {
    Post(String),
    Draft(bool),
}

impl Origin {
    fn focus_key(&self, id: &str) -> String {
        match self {
            Self::Post(_) => id.into(),
            Self::Draft(reply) => format!("{}:{id}", draft_source(*reply)),
        }
    }
}

fn draft_source(reply: bool) -> &'static str {
    if reply { "reply" } else { "channel" }
}

fn draft_image<'a>(view: &'a Snapshot, reply: bool, id: &str) -> Option<&'a FileInfo> {
    let room = view.selection.room.as_ref()?;
    if view.denied_rooms.contains_key(room) || (reply && view.selection.root.is_none()) {
        return None;
    }
    let (files, delivery) = if reply {
        (&view.reply_files, &view.thread_delivery)
    } else {
        (&view.draft_files, &view.channel_delivery)
    };
    if delivery.busy || !delivery.attempt.is_empty() {
        return None;
    }
    draft_preview::image(files, id)
}

#[derive(Clone)]
struct Gallery {
    epoch: u64,
    intent: u64,
    membership: u64,
    selection: Selection,
    origin: Origin,
    opener: String,
}

impl Gallery {
    fn matches(&self, view: &Snapshot, intent: u64) -> bool {
        view.signed_in
            && self.epoch == view.epoch
            && self.intent == view.intent
            && self.intent == intent
            && self.membership == view.membership_revision
            && self.selection == view.selection
            && self.selection.room.as_deref().is_some_and(|id| {
                !view.denied_rooms.contains_key(id) && view.rooms.iter().any(|room| room.id == id)
            })
    }
}

pub(super) type Pixels = (u32, u32, Vec<u8>);

pub(super) enum Load {
    AccessLost,
    Missing,
    Available(Option<Pixels>),
    Animation(gif::Playback),
}

#[derive(Default)]
struct Request {
    ticket: u64,
    file: SharedString,
}

impl Request {
    fn replace(&mut self, file: SharedString) -> u64 {
        self.ticket = self.ticket.wrapping_add(1);
        self.file = file;
        self.ticket
    }

    fn accepts(&self, ticket: u64, file: &SharedString) -> bool {
        self.ticket == ticket && &self.file == file
    }
}

#[derive(Default)]
struct State {
    gallery: Option<Gallery>,
    request: Request,
    pending: Option<tokio::task::JoinHandle<()>>,
    cancelled: Option<Arc<AtomicBool>>,
    animation: Option<gif::Playback>,
}

impl State {
    fn cancel_pending(&mut self) {
        if let Some(cancelled) = self.cancelled.take() {
            cancelled.store(true, Ordering::Release);
        }
        if let Some(task) = self.pending.take() {
            task.abort();
        }
    }
}

type LocalTask = std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>;

struct Preview {
    ui: slint::Weak<Postroom>,
    commands: crate::Sender,
    dispatch: fn(LocalTask),
    runtime: tokio::runtime::Handle,
    view: Ui,
    slot: ClientSlot,
    navigation: Navigation,
    decoder: Arc<tokio::sync::Semaphore>,
    playback_timer: slint::Timer,
    state: RefCell<State>,
}

pub(crate) fn wire_preview(
    ui: &Postroom,
    runtime: tokio::runtime::Handle,
    view: Ui,
    slot: ClientSlot,
    navigation: Navigation,
    commands: crate::Sender,
) {
    wire_preview_with_dispatch(ui, runtime, view, slot, navigation, commands, |task| {
        let _ = slint::spawn_local(task);
    });
}

pub(crate) fn wire_preview_with_dispatch(
    ui: &Postroom,
    runtime: tokio::runtime::Handle,
    view: Ui,
    slot: ClientSlot,
    navigation: Navigation,
    commands: crate::Sender,
    dispatch: fn(LocalTask),
) {
    let preview = Rc::new(Preview {
        ui: ui.as_weak(),
        commands,
        dispatch,
        runtime,
        view,
        slot,
        navigation,
        decoder: Arc::new(tokio::sync::Semaphore::new(1)),
        playback_timer: slint::Timer::default(),
        state: RefCell::default(),
    });
    let global = ui.global::<MediaPreview>();
    let work = preview.clone();
    global.on_open(move |id| work.open(id));
    let work = preview.clone();
    global.on_open_draft(move |id, reply| work.open_draft(id, reply));
    let work = preview.clone();
    global.on_close(move |restore| work.close(restore));
    let work = preview.clone();
    global.on_step(move |step| work.step(step));
    let work = preview.clone();
    global.on_toggle_playback(move || work.toggle_playback());
    global.on_selected_for_save(move || preview.selected_for_save());
}

pub(crate) fn sync_preview(ui: &Postroom, view: &Snapshot) {
    let preview = ui.global::<MediaPreview>();
    let file = preview.get_file();
    if file.is_empty() {
        return;
    }
    let draft = preview.get_draft_source();
    if !draft.is_empty() {
        if draft_image(view, draft == "reply", file.as_str()).is_none() {
            preview.invoke_close(false);
        }
        return;
    }
    let post = preview.get_post();
    let Some(files) = images(view, post.as_str()) else {
        preview.invoke_close(false);
        return;
    };
    if let Some(index) = position(&files, file.as_str()) {
        preview.set_position(index as i32 + 1);
        preview.set_count(files.len() as i32);
    } else {
        preview.invoke_close(false);
    }
}

impl Preview {
    fn observe_access(&self, client: Client, gallery: &Gallery) -> Client {
        let sender = self.commands.clone();
        let epoch = gallery.epoch;
        let selection = gallery.selection.clone();
        client.on_missing_membership(move |room| {
            if selection.room.as_deref() == Some(room) {
                let _ = sender.send(crate::controller::Command::MissingMembership {
                    epoch,
                    team: Some(selection.team.clone()),
                    room: room.to_owned(),
                });
            }
        })
    }

    fn client(&self, view: &Snapshot) -> Option<Client> {
        let (client, epoch) = self.slot.lock().unwrap().clone()?;
        (view.signed_in
            && view.epoch == epoch
            && client.server() == view.server
            && client.me().username == view.account)
            .then_some(client)
    }

    fn current(&self, gallery: &Gallery) -> Option<(Arc<Snapshot>, Client)> {
        let view = self.view.lock().unwrap().view.clone();
        if !gallery.matches(&view, self.navigation.load(Ordering::Acquire)) {
            return None;
        }
        let client = self.client(&view)?;
        Some((view, client))
    }

    fn open(self: &Rc<Self>, id: SharedString) {
        let Some(ui) = self.ui.upgrade() else { return };
        if !ui.global::<MediaPreview>().get_file().is_empty() {
            return;
        }
        let view = self.view.lock().unwrap().view.clone();
        let Some(post) = owning_post(&view, id.as_str()) else {
            return;
        };
        let gallery = Gallery {
            epoch: view.epoch,
            intent: view.intent,
            membership: view.membership_revision,
            selection: view.selection.clone(),
            origin: Origin::Post(post.clone()),
            opener: id.to_string(),
        };
        let Some((view, client)) = self.current(&gallery) else {
            return;
        };
        let Some(files) = images(&view, &post) else {
            return;
        };
        let Some(index) = position(&files, id.as_str()) else {
            return;
        };
        ui.global::<MediaPreview>().set_return_focus("".into());
        self.load(&ui, gallery, client, files[index], index, files.len());
    }

    fn open_draft(self: &Rc<Self>, id: SharedString, reply: bool) {
        let Some(ui) = self.ui.upgrade() else { return };
        if !ui.global::<MediaPreview>().get_file().is_empty() {
            return;
        }
        let view = self.view.lock().unwrap().view.clone();
        let origin = Origin::Draft(reply);
        let gallery = Gallery {
            epoch: view.epoch,
            intent: view.intent,
            membership: view.membership_revision,
            selection: view.selection.clone(),
            opener: origin.focus_key(id.as_str()),
            origin,
        };
        let Some((view, client)) = self.current(&gallery) else {
            return;
        };
        let Some(file) = draft_image(&view, reply, id.as_str()) else {
            return;
        };
        ui.global::<MediaPreview>().set_return_focus("".into());
        self.load(&ui, gallery, client, file, 0, 1);
    }

    fn step(self: &Rc<Self>, step: i32) {
        let Some(ui) = self.ui.upgrade() else { return };
        let Some(gallery) = self.state.borrow().gallery.clone() else {
            return;
        };
        let Origin::Post(post) = &gallery.origin else {
            return;
        };
        let Some((view, client)) = self.current(&gallery) else {
            self.close(false);
            return;
        };
        let id = ui.global::<MediaPreview>().get_file();
        let Some(files) = images(&view, post) else {
            self.close(false);
            return;
        };
        let Some(index) = position(&files, id.as_str()) else {
            self.close(false);
            return;
        };
        let Some(next) = adjacent(index, files.len(), step) else {
            return;
        };
        self.load(&ui, gallery, client, files[next], next, files.len());
    }

    fn selected_for_save(&self) -> SharedString {
        let Some(ui) = self.ui.upgrade() else {
            return "".into();
        };
        let preview = ui.global::<MediaPreview>();
        let Some(gallery) = self.state.borrow().gallery.clone() else {
            return "".into();
        };
        let Origin::Post(post) = &gallery.origin else {
            return "".into();
        };
        let id = preview.get_file();
        if !preview.get_can_save() {
            return "".into();
        }
        let visible = self.current(&gallery).is_some_and(|(view, _)| {
            images(&view, post).is_some_and(|files| position(&files, id.as_str()).is_some())
        });
        if visible {
            id
        } else {
            self.close(false);
            "".into()
        }
    }

    fn close(&self, restore: bool) {
        self.playback_timer.stop();
        let mut state = self.state.borrow_mut();
        state.cancel_pending();
        state.animation = None;
        state.request.replace("".into());
        let gallery = state.gallery.take();
        drop(state);
        if let Some(ui) = self.ui.upgrade() {
            let preview = ui.global::<MediaPreview>();
            let opener =
                gallery.map_or_else(|| preview.get_file(), |gallery| gallery.opener.into());
            preview.set_file("".into());
            preview.set_post("".into());
            preview.set_draft_source("".into());
            preview.set_name("".into());
            preview.set_pixels(slint::Image::default());
            preview.set_state("".into());
            preview.set_can_save(false);
            preview.set_animated(false);
            preview.set_playing(false);
            preview.set_position(0);
            preview.set_count(0);
            preview.set_return_focus(if restore { opener } else { "".into() });
        }
    }

    fn load(
        self: &Rc<Self>,
        ui: &Postroom,
        gallery: Gallery,
        client: Client,
        selected: &FileInfo,
        index: usize,
        count: usize,
    ) {
        let Some(room) = gallery.selection.room.clone() else {
            return;
        };
        let id: SharedString = selected.id.as_str().into();
        let is_gif = gif::is_gif(selected);
        let preview = ui.global::<MediaPreview>();
        if preview.get_file().is_empty() {
            // The popup otherwise saves the current control and restores it
            // even when navigation closes the preview without an opener.
            // Explicit dismissals already restore the correct button.
            let window = i_slint_core::window::WindowInner::from_pub(ui.window());
            let focused = window.focus_item.borrow().upgrade();
            if let Some(focused) = focused {
                window.set_focus_item(
                    &focused,
                    false,
                    i_slint_core::input::FocusReason::PopupActivation,
                );
            }
        }
        preview.set_can_save(false);
        preview.set_animated(false);
        preview.set_playing(false);
        preview.set_name("".into());
        preview.set_pixels(slint::Image::default());
        preview.set_state("loading".into());
        match &gallery.origin {
            Origin::Post(post) => {
                preview.set_draft_source("".into());
                preview.set_post(post.as_str().into());
            }
            Origin::Draft(reply) => {
                preview.set_draft_source(draft_source(*reply).into());
                preview.set_post("".into());
            }
        }
        preview.set_position(index as i32 + 1);
        preview.set_count(count as i32);
        preview.set_file(id.clone());

        self.playback_timer.stop();
        let mut state = self.state.borrow_mut();
        state.cancel_pending();
        state.animation = None;
        state.gallery = Some(gallery.clone());
        let ticket = state.request.replace(id.clone());
        let decoder = self.decoder.clone();
        let file = id.to_string();
        let view = self.view.clone();
        let slot = self.slot.clone();
        let navigation = self.navigation.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        state.cancelled = Some(cancelled.clone());
        let client = self.observe_access(client, &gallery);
        let (tx, rx) = tokio::sync::oneshot::channel();
        state.pending = Some(self.runtime.spawn(async move {
            let result = match gallery.origin {
                Origin::Post(post) if is_gif => {
                    gif::load(client, &room, &post, &file, decoder, cancelled).await
                }
                Origin::Post(_) => load_pixels(client, &room, &file, decoder).await,
                Origin::Draft(reply) => {
                    let root = reply.then_some(gallery.selection.root.as_deref()).flatten();
                    let user = client.me().id.clone();
                    let server = client.server().to_owned();
                    let current = || {
                        let view = view.lock().unwrap().view.clone();
                        gallery.matches(&view, navigation.load(Ordering::Acquire))
                            && draft_image(&view, reply, &file).is_some()
                            && slot
                                .lock()
                                .unwrap()
                                .as_ref()
                                .is_some_and(|(client, epoch)| {
                                    *epoch == gallery.epoch
                                        && client.me().id == user
                                        && client.server() == server
                                })
                    };
                    draft_preview::load(client, &room, root, file.clone(), decoder, current).await
                }
            };
            let _ = tx.send(result);
        }));
        let work = self.clone();
        (self.dispatch)(Box::pin(async move {
            if let Ok(result) = rx.await {
                work.complete(ticket, id, result);
            }
        }));
    }

    fn complete(&self, ticket: u64, id: SharedString, result: Load) {
        let Some(ui) = self.ui.upgrade() else { return };
        let preview = ui.global::<MediaPreview>();
        let gallery = {
            let mut state = self.state.borrow_mut();
            if !state.request.accepts(ticket, &id) || preview.get_file() != id {
                return;
            }
            state.pending.take();
            state.gallery.clone()
        };
        let Some(gallery) = gallery else { return };
        let Some((view, _)) = self.current(&gallery) else {
            self.close(false);
            return;
        };
        let info = match &gallery.origin {
            Origin::Post(post) => posts(&view).find(|row| &row.id == post).and_then(|row| {
                row.files
                    .iter()
                    .find(|file| file.id == id.as_str() && published_image(file))
            }),
            Origin::Draft(reply) => draft_image(&view, *reply, id.as_str()),
        };
        let Some(info) = info else {
            self.close(false);
            return;
        };
        match result {
            Load::AccessLost => self.close(false),
            Load::Missing => preview.set_state("error".into()),
            Load::Available(decoded) => {
                preview.set_name(info.name.as_str().into());
                preview.set_can_save(matches!(gallery.origin, Origin::Post(_)));
                if let Some(pixels) = decoded {
                    set_pixels(&preview, &pixels);
                    preview.set_state("ready".into());
                } else {
                    preview.set_state("error".into());
                }
            }
            Load::Animation(animation) => {
                if !matches!(gallery.origin, Origin::Post(_)) || !gif::is_gif(info) {
                    self.close(false);
                    return;
                }
                preview.set_name(info.name.as_str().into());
                preview.set_can_save(true);
                // Reduce Motion integration point: GIFs are paused on open
                // in every mode. An explicit Play is required.
                preview.set_animated(animation.animated());
                set_pixels(&preview, animation.pixels());
                preview.set_state("ready".into());
                self.state.borrow_mut().animation = Some(animation);
            }
        }
    }

    fn animation_scope(&self, ui: &Postroom, id: &str) -> Option<(Client, String, String)> {
        if !ui.window().is_visible() || ui.window().is_minimized() {
            return None;
        }
        let gallery = self.state.borrow().gallery.clone()?;
        let (view, client) = self.current(&gallery)?;
        let Origin::Post(post) = gallery.origin else {
            return None;
        };
        let row = posts(&view).find(|row| row.id == post)?;
        row.files
            .iter()
            .any(|file| file.id == id && gif::is_gif(file))
            .then_some((client, gallery.selection.room?, post))
    }

    fn toggle_playback(self: &Rc<Self>) {
        let Some(ui) = self.ui.upgrade() else { return };
        let preview = ui.global::<MediaPreview>();
        let id = preview.get_file();
        let Some((client, room, post)) = self.animation_scope(&ui, id.as_str()) else {
            self.close(false);
            return;
        };
        let mut state = self.state.borrow_mut();
        let Some(animation) = state.animation.as_mut().filter(|gif| gif.animated()) else {
            return;
        };
        if animation.playing() {
            animation.toggle();
            drop(state);
            self.playback_timer.stop();
            preview.set_playing(false);
            return;
        }
        if state.pending.is_some() {
            return;
        }
        let ticket = state.request.ticket;
        let Some(gallery) = state.gallery.as_ref() else {
            return;
        };
        let client = self.observe_access(client, gallery);
        let file = id.to_string();
        let (tx, rx) = tokio::sync::oneshot::channel();
        state.pending = Some(self.runtime.spawn(async move {
            let _ = tx.send(
                client
                    .require_post_attachment(&room, &post, &file)
                    .await
                    .is_ok(),
            );
        }));
        let work = self.clone();
        (self.dispatch)(Box::pin(async move {
            if let Ok(allowed) = rx.await {
                work.playback_verified(ticket, id, allowed);
            }
        }));
    }

    fn playback_verified(self: &Rc<Self>, ticket: u64, id: SharedString, allowed: bool) {
        let Some(ui) = self.ui.upgrade() else { return };
        if !self.state.borrow().request.accepts(ticket, &id)
            || ui.global::<MediaPreview>().get_file() != id
        {
            return;
        }
        if !allowed || self.animation_scope(&ui, id.as_str()).is_none() {
            self.close(false);
            return;
        }
        let mut state = self.state.borrow_mut();
        state.pending.take();
        if let Some(animation) = state.animation.as_mut() {
            animation.toggle();
        }
        drop(state);
        self.show_playback(&ui, ticket, id);
    }

    fn show_playback(self: &Rc<Self>, ui: &Postroom, ticket: u64, id: SharedString) {
        let state = self.state.borrow();
        let Some(animation) = state.animation.as_ref() else {
            return;
        };
        let preview = ui.global::<MediaPreview>();
        preview.set_playing(animation.playing());
        if !animation.playing() {
            return;
        }
        set_pixels(&preview, animation.pixels());
        let weak = Rc::downgrade(self);
        self.playback_timer
            .start(slint::TimerMode::SingleShot, animation.delay(), move || {
                let Some(work) = weak.upgrade() else { return };
                let Some(ui) = work.ui.upgrade() else { return };
                if !work.state.borrow().request.accepts(ticket, &id)
                    || ui.global::<MediaPreview>().get_file() != id
                {
                    return;
                }
                if work.animation_scope(&ui, id.as_str()).is_none() {
                    work.close(false);
                    return;
                }
                if let Some(animation) = work.state.borrow_mut().animation.as_mut() {
                    animation.advance();
                }
                work.show_playback(&ui, ticket, id.clone());
            });
    }
}

fn set_pixels(preview: &MediaPreview<'_>, (width, height, bytes): &Pixels) {
    let pixels =
        slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(bytes, *width, *height);
    preview.set_pixels(slint::Image::from_rgba8(pixels));
}

async fn load_pixels(
    client: Client,
    room: &str,
    file: &str,
    decoder: Arc<tokio::sync::Semaphore>,
) -> Load {
    if client.require_membership(room).await.is_err() {
        return Load::AccessLost;
    }
    let Ok(bytes) = client.image_thumbnail(file).await else {
        return Load::Missing;
    };
    let Ok(permit) = decoder.acquire_owned().await else {
        return Load::Missing;
    };
    // The permit lives inside the blocking task, even after the caller aborts.
    let decoded = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        raster(&bytes)
    })
    .await
    .ok()
    .flatten();
    if client.require_membership(room).await.is_err() {
        return Load::AccessLost;
    }
    Load::Available(decoded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::RoomLine;

    fn file(id: &str, mime: &str) -> FileInfo {
        FileInfo {
            id: id.into(),
            name: id.into(),
            size: None,
            mime_type: Some(mime.into()),
        }
    }

    fn post(id: &str, files: Vec<FileInfo>) -> PostLine {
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
            files,
            reactions: Vec::new(),
        }
    }

    #[test]
    fn only_images_from_the_owning_post_are_navigable() {
        let first = file("first", "image/png");
        let second = file("second", "image/jpeg");
        let mut view = Snapshot {
            posts: vec![post(
                "channel-post",
                vec![
                    first.clone(),
                    file("document", "text/plain"),
                    second,
                    first.clone(),
                ],
            )],
            replies: vec![post("thread-reply", vec![file("reply", "image/jpeg")])],
            ..Snapshot::default()
        };
        assert_eq!(owning_post(&view, "first").as_deref(), Some("channel-post"));
        assert_eq!(owning_post(&view, "reply").as_deref(), Some("thread-reply"));
        assert!(owning_post(&view, "document").is_none());
        let files = images(&view, "channel-post").unwrap();
        assert_eq!(
            files
                .iter()
                .map(|file| file.id.as_str())
                .collect::<Vec<_>>(),
            ["first", "second"]
        );
        assert_eq!(position(&files, "reply"), None);
        assert_eq!(adjacent(0, files.len(), -1), None);
        assert_eq!(adjacent(0, files.len(), 1), Some(1));
        assert_eq!(adjacent(1, files.len(), 1), None);
        assert_eq!(adjacent(1, files.len(), -1), Some(0));
        assert_eq!(adjacent(0, files.len(), 2), None);

        view.replies[0].files.push(first);
        assert!(owning_post(&view, "first").is_none());
    }

    #[test]
    fn late_completion_cannot_replace_a_preview_reopened_for_the_same_id() {
        i_slint_backend_testing::init_no_event_loop();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let ui = Postroom::new().unwrap();
        let work = Preview {
            ui: ui.as_weak(),
            commands: tokio::sync::mpsc::unbounded_channel().0,
            dispatch: |_| unreachable!("the late completion cannot launch another job"),
            runtime: runtime.handle().clone(),
            view: Ui::default(),
            slot: ClientSlot::default(),
            navigation: Navigation::default(),
            decoder: Arc::new(tokio::sync::Semaphore::new(1)),
            playback_timer: slint::Timer::default(),
            state: RefCell::default(),
        };
        let preview = ui.global::<MediaPreview>();
        let id: SharedString = "image".into();
        let retired = work.state.borrow_mut().request.replace(id.clone());
        preview.set_file(id.clone());
        work.close(false);
        {
            let mut state = work.state.borrow_mut();
            state.request.replace(id.clone());
            state.gallery = Some(Gallery {
                epoch: 1,
                intent: 1,
                membership: 1,
                selection: Selection::default(),
                origin: Origin::Draft(false),
                opener: "channel:image".into(),
            });
        }
        preview.set_file(id.clone());
        preview.set_state("ready".into());
        preview.set_pixels(slint::Image::from_rgba8(slint::SharedPixelBuffer::new(
            2, 2,
        )));
        work.complete(
            retired,
            id.clone(),
            Load::Available(Some((1, 1, vec![0; 4]))),
        );
        assert_eq!(preview.get_file(), id);
        assert_eq!(preview.get_pixels().size().width, 2);
    }

    #[test]
    fn delayed_pixels_require_the_current_image_and_access_scope() {
        let mut request = Request::default();
        let first: SharedString = "first".into();
        let second: SharedString = "second".into();
        let first_ticket = request.replace(first.clone());
        let second_ticket = request.replace(second.clone());
        assert!(!request.accepts(first_ticket, &first));
        assert!(!request.accepts(second_ticket, &first));
        assert!(request.accepts(second_ticket, &second));
        request.replace("".into()); // Close.
        request.replace(first.clone()); // Reopen the same image.
        assert!(!request.accepts(first_ticket, &first));

        let mut view = Snapshot {
            signed_in: true,
            epoch: 5,
            intent: 7,
            membership_revision: 11,
            rooms: vec![RoomLine {
                id: "room".into(),
                name: "Room".into(),
                detail: String::new(),
                unread: 0,
                mentions: 0,
                last_post_at: 0,
                direct: false,
            }],
            posts: vec![post("post", vec![file("first", "image/png")])],
            ..Snapshot::default()
        };
        view.selection.room(Some("room".into()));
        let gallery = Gallery {
            epoch: 5,
            intent: 7,
            membership: 11,
            selection: view.selection.clone(),
            origin: Origin::Post("post".into()),
            opener: first.to_string(),
        };
        assert!(gallery.matches(&view, 7));
        assert!(!gallery.matches(&view, 8)); // A newer navigation is pending.
        let mut new_account = view.clone();
        new_account.epoch += 1;
        assert!(!gallery.matches(&new_account, 7));
        let mut new_thread = view.clone();
        new_thread.selection.thread(Some("thread".into()));
        assert!(!gallery.matches(&new_thread, 7));
        let mut revoked = view.clone();
        revoked.membership_revision += 1;
        assert!(!gallery.matches(&revoked, 7));
        revoked.membership_revision -= 1;
        revoked.rooms.clear();
        assert!(!gallery.matches(&revoked, 7));
        view.posts[0].files.clear();
        assert_eq!(position(&images(&view, "post").unwrap(), "first"), None);
    }

    #[test]
    fn posted_gifs_join_only_their_gallery_and_stay_out_of_draft_preview() {
        let gif = file("animation", "image/gif");
        let mut view = Snapshot {
            posts: vec![
                post("first", vec![gif.clone(), file("photo", "image/jpeg")]),
                post("second", vec![file("other", "image/gif")]),
            ],
            draft_files: vec![gif],
            ..Snapshot::default()
        };
        view.selection.room(Some("room".into()));
        assert_eq!(owning_post(&view, "animation").as_deref(), Some("first"));
        let files = images(&view, "first").unwrap();
        assert_eq!(position(&files, "animation"), Some(0));
        assert_eq!(position(&files, "photo"), Some(1));
        assert_eq!(position(&files, "other"), None);
        assert!(draft_image(&view, false, "animation").is_none());
    }

    #[test]
    fn a_draft_preview_uses_only_its_editor_and_its_own_focus_key() {
        let mut view = Snapshot {
            draft_files: vec![file("same", "image/png"), file("neighbour", "image/jpeg")],
            reply_files: vec![file("same", "image/jpeg"), file("reply", "image/png")],
            ..Snapshot::default()
        };
        view.selection.room(Some("room".into()));
        view.selection.thread(Some("thread".into()));
        assert_eq!(
            draft_image(&view, false, "same")
                .unwrap()
                .mime_type
                .as_deref(),
            Some("image/png")
        );
        assert_eq!(
            draft_image(&view, true, "same")
                .unwrap()
                .mime_type
                .as_deref(),
            Some("image/jpeg")
        );
        assert!(draft_image(&view, true, "neighbour").is_none());
        assert!(draft_image(&view, false, "reply").is_none());
        assert_ne!(
            Origin::Draft(false).focus_key("same"),
            Origin::Draft(true).focus_key("same")
        );
        assert_ne!(
            Origin::Draft(true).focus_key("same"),
            Origin::Post("post".into()).focus_key("same")
        );
        view.draft_files.remove(0);
        assert!(draft_image(&view, false, "same").is_none());
        assert!(draft_image(&view, false, "neighbour").is_some());
        assert!(draft_image(&view, true, "same").is_some());
        view.thread_delivery.busy = true;
        assert!(draft_image(&view, true, "same").is_none());
    }
}
