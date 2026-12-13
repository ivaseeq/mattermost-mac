//! X11-parented freedesktop FileChooser. No fallback executable or GTK dependency.
use crate::{
    Command, ComponentHandle, Navigation, Postroom, Sender, Ui, Visibility,
    controller::AttachmentScope,
};
use futures_util::StreamExt;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{collections::HashMap, fmt, path::PathBuf, sync::atomic::Ordering, time::Duration};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

const DESTINATION: &str = "org.freedesktop.portal.Desktop";
const DESKTOP: &str = "/org/freedesktop/portal/desktop";
const CHOOSER: &str = "org.freedesktop.portal.FileChooser";
const REQUEST: &str = "org.freedesktop.portal.Request";

#[derive(Default)]
pub(crate) struct DialogGate {
    open: bool,
    allowed: bool,
}

impl DialogGate {
    pub(crate) fn is_open(&self) -> bool {
        self.open
    }
    fn begin(&mut self) -> bool {
        if self.open {
            return false;
        }
        self.open = true;
        self.allowed = true;
        true
    }
    pub(crate) fn invalidate(&mut self) {
        self.allowed = false;
    }
    fn finish(&mut self) -> bool {
        let accepted = self.open && self.allowed;
        *self = Self::default();
        accepted
    }
}

#[derive(Clone)]
enum Action {
    Attach(bool),
    Save { id: String, name: String },
}

impl Action {
    fn reply(&self) -> bool {
        matches!(self, Self::Attach(true))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DialogError {
    UnsupportedWindow,
    Unavailable,
    InvalidResponse,
    Timeout,
}

impl fmt::Display for DialogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::UnsupportedWindow => "File dialogs are currently supported on Linux X11 only.",
            Self::Unavailable => "The desktop file chooser is unavailable. Check that a file chooser portal is running.",
            Self::InvalidResponse => "The desktop file chooser didn’t return a usable local file.",
            Self::Timeout => "The desktop file chooser timed out. Try again.",
        })
    }
}

fn x11_parent(ui: &Postroom) -> Result<String, DialogError> {
    let handle = ui.window().window_handle();
    let window = handle
        .window_handle()
        .map_err(|_| DialogError::UnsupportedWindow)?;
    match window.as_raw() {
        RawWindowHandle::Xlib(h) if h.window != 0 => Ok(format!("x11:{:x}", h.window)),
        RawWindowHandle::Xcb(h) => Ok(format!("x11:{:x}", h.window)),
        _ => Err(DialogError::UnsupportedWindow),
    }
}

fn save_name(suggested: &str) -> String {
    let cleaned: String = suggested
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, ':'))
        .take(160)
        .collect();
    match cleaned.trim() {
        "" | "." | ".." => "attachment".into(),
        name => name.into(),
    }
}

#[derive(Debug, Eq, PartialEq)]
enum DialogOutcome {
    Attachments(Vec<PathBuf>),
    Save(PathBuf),
    Cancelled,
    Closed,
}

const CLOSED_NOTICE: &str = "The file chooser closed without selecting a file.";

fn selected_paths(
    attach: bool,
    code: u32,
    details: HashMap<String, OwnedValue>,
) -> Result<DialogOutcome, DialogError> {
    match code {
        1 => return Ok(DialogOutcome::Cancelled),
        // Code 2 doesn't identify who or what ended the interaction. Some
        // backends use it for Escape, and others can use it for a failure.
        2 => return Ok(DialogOutcome::Closed),
        0 => {}
        _ => return Err(DialogError::InvalidResponse),
    }
    let data = details
        .into_iter()
        .find(|(key, _)| key == "uris")
        .map(|(_, v)| v)
        .ok_or(DialogError::InvalidResponse)?;
    let uris = Vec::<String>::try_from(data).map_err(|_| DialogError::InvalidResponse)?;
    if uris.is_empty() || (!attach && uris.len() != 1) {
        return Err(DialogError::InvalidResponse);
    }
    let paths = uris
        .iter()
        .map(|uri| local_path(uri))
        .collect::<Result<Vec<_>, _>>()?;
    if attach {
        Ok(DialogOutcome::Attachments(paths))
    } else {
        let [path] = paths.try_into().map_err(|_| DialogError::InvalidResponse)?;
        Ok(DialogOutcome::Save(path))
    }
}

fn local_path(uri: &str) -> Result<PathBuf, DialogError> {
    let url = url::Url::parse(uri).map_err(|_| DialogError::InvalidResponse)?;
    if url.scheme() != "file"
        || url.host_str().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(DialogError::InvalidResponse);
    }
    url.to_file_path().map_err(|_| DialogError::InvalidResponse)
}

async fn choose(parent: String, action: Action) -> Result<DialogOutcome, DialogError> {
    let connection = tokio::time::timeout(Duration::from_secs(5), zbus::Connection::session())
        .await
        .map_err(|_| DialogError::Timeout)?
        .map_err(|_| DialogError::Unavailable)?;
    let token = format!("postroom_{}", uuid::Uuid::new_v4().simple());
    let sender = connection
        .unique_name()
        .ok_or(DialogError::Unavailable)?
        .as_str()
        .trim_start_matches(':')
        .replace('.', "_");
    let path = format!("{DESKTOP}/request/{sender}/{token}");
    let portal = zbus::Proxy::new(&connection, DESTINATION, DESKTOP, CHOOSER)
        .await
        .map_err(|_| DialogError::Unavailable)?;
    let request = zbus::Proxy::new(&connection, DESTINATION, path.as_str(), REQUEST)
        .await
        .map_err(|_| DialogError::Unavailable)?;
    // Subscribe to the predicted request object before selection can complete.
    let mut responses = request
        .receive_signal("Response")
        .await
        .map_err(|_| DialogError::Unavailable)?;
    let mut options = HashMap::from([
        ("handle_token", Value::from(token)),
        ("modal", Value::from(true)),
    ]);
    let attach = matches!(action, Action::Attach(_));
    let (method, title) = match action {
        Action::Attach(_) => {
            options.insert("multiple", Value::from(true));
            ("OpenFile", "Attach files")
        }
        Action::Save { name, .. } => {
            options.insert("current_name", Value::from(save_name(&name)));
            ("SaveFile", "Save attachment")
        }
    };
    let asked = tokio::time::timeout(
        Duration::from_secs(10),
        portal.call::<_, _, OwnedObjectPath>(method, &(parent, title, options)),
    )
    .await;
    match asked {
        Ok(Ok(actual)) if actual.as_str() == path => {}
        Ok(Ok(_)) => return Err(DialogError::InvalidResponse),
        Ok(Err(_)) => return Err(DialogError::Unavailable),
        Err(_) => {
            let _ = tokio::time::timeout(
                Duration::from_secs(1),
                request.call::<_, _, ()>("Close", &()),
            )
            .await;
            return Err(DialogError::Timeout);
        }
    }
    let interested = tokio::time::timeout(Duration::from_secs(5 * 60), responses.next()).await;
    let response = match interested {
        Ok(Some(response)) => response,
        Ok(None) => return Err(DialogError::Unavailable),
        Err(_) => {
            let _ = tokio::time::timeout(
                Duration::from_secs(1),
                request.call::<_, _, ()>("Close", &()),
            )
            .await;
            return Err(DialogError::Timeout);
        }
    };
    let (code, details): (u32, HashMap<String, OwnedValue>) = response
        .body()
        .deserialize()
        .map_err(|_| DialogError::InvalidResponse)?;
    selected_paths(attach, code, details)
}

struct DialogContext {
    epoch: u64,
    intent: u64,
    selection: crate::workspace::Selection,
}

impl DialogContext {
    fn matches(&self, view: &crate::Snapshot, current_intent: u64) -> bool {
        view.signed_in
            && view.epoch == self.epoch
            && view.selection == self.selection
            && self.intent == current_intent
    }
}

struct Dialogs {
    window: slint::Weak<Postroom>,
    state: Ui,
    commands: Sender,
    visibility: Visibility,
    navigation: Navigation,
    runtime: tokio::runtime::Handle,
}

fn attachment_name(view: &crate::Snapshot, id: &str) -> Option<String> {
    view.posts
        .iter()
        .chain(&view.replies)
        .chain(&view.thread_parent)
        .flat_map(|post| &post.files)
        .find(|file| file.id == id)
        .map(|file| file.name.clone())
}

impl Dialogs {
    fn start(self: &std::rc::Rc<Self>, action: Action) {
        let Some(ui) = self.window.upgrade() else {
            return;
        };
        if self.state.lock().unwrap().file_dialog.is_open() {
            return;
        }
        let parent = match x11_parent(&ui) {
            Ok(parent) => parent,
            Err(error) => {
                let epoch = self.state.lock().unwrap().view.epoch;
                let _ = self
                    .commands
                    .send(Command::Notice(epoch, error.to_string()));
                return;
            }
        };
        let (context, destination, attachment_scope) = {
            let mut ui = self.state.lock().unwrap();
            let intent = self.navigation.load(Ordering::Acquire);
            if !ui.view.signed_in || ui.view.intent != intent {
                return;
            }
            let Some(destination) = ui.view.selection.destination(action.reply()) else {
                return;
            };
            if !ui.file_dialog.begin() {
                return;
            }
            (
                DialogContext {
                    epoch: ui.view.epoch,
                    intent,
                    selection: ui.view.selection.clone(),
                },
                destination,
                AttachmentScope::capture(&ui.view, intent, action.reply()),
            )
        };
        ui.set_file_chooser_feedback("".into());
        *self.visibility.lock().unwrap() = None;
        let work = self.clone();
        let task_action = action.clone();
        let result = slint::spawn_local(async move {
            let result = work
                .runtime
                .spawn(choose(parent, task_action))
                .await
                .unwrap_or(Err(DialogError::Unavailable));
            let mut ui = work.state.lock().unwrap();
            if !ui.file_dialog.finish()
                || !context.matches(&ui.view, work.navigation.load(Ordering::Acquire))
            {
                return;
            }
            if let Action::Save { id, .. } = &action
                && attachment_name(&ui.view, id).is_none()
            {
                return;
            }
            let epoch = context.epoch;
            let command = match (action, result) {
                (Action::Attach(_), Ok(DialogOutcome::Attachments(paths))) => {
                    let Some(scope) = attachment_scope.filter(|scope| {
                        scope.matches(&ui.view, work.navigation.load(Ordering::Acquire))
                    }) else {
                        return;
                    };
                    Command::PickAttachments(scope, paths.into())
                }
                (Action::Save { id, .. }, Ok(DialogOutcome::Save(path))) => {
                    Command::Download(epoch, destination, id, path)
                }
                (_, Ok(DialogOutcome::Cancelled)) => return,
                (_, Ok(DialogOutcome::Closed)) => {
                    drop(ui);
                    if let Some(window) = work.window.upgrade() {
                        window.set_file_chooser_feedback(CLOSED_NOTICE.into());
                    }
                    return;
                }
                (_, Err(error)) => Command::Notice(epoch, error.to_string()),
                _ => Command::Notice(epoch, DialogError::InvalidResponse.to_string()),
            };
            let _ = work.commands.send(command);
        });
        if result.is_err() {
            self.state.lock().unwrap().file_dialog.finish();
        }
    }
}

pub(crate) fn wire(
    ui: &Postroom,
    state: &Ui,
    commands: &Sender,
    visibility: &Visibility,
    navigation: &Navigation,
    runtime: tokio::runtime::Handle,
) {
    let work = std::rc::Rc::new(Dialogs {
        window: ui.as_weak(),
        state: state.clone(),
        commands: commands.clone(),
        visibility: visibility.clone(),
        navigation: navigation.clone(),
        runtime,
    });
    let open = work.clone();
    ui.on_attach_file(move |reply| open.start(Action::Attach(reply)));
    let save = work.clone();
    ui.on_download_file(move |id| {
        let name = attachment_name(&save.state.lock().unwrap().view, id.as_str());
        if let Some(name) = name {
            save.start(Action::Save {
                id: id.into(),
                name,
            });
        }
    });
    ui.on_remove_file(move |id, reply| {
        let ui = work.state.lock().unwrap();
        if let Some(key) = ui.view.selection.destination(reply) {
            let _ = work
                .commands
                .send(Command::RemoveAttachment(ui.view.epoch, key, id.into()));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn uri_details(uris: Vec<String>) -> HashMap<String, OwnedValue> {
        HashMap::from([("uris".into(), Value::new(uris).try_into().unwrap())])
    }

    #[test]
    fn dialog_returns_local_paths_and_distinguishes_cancel() {
        let one = |uri: &str| uri_details(vec![uri.to_owned()]);
        assert_eq!(
            selected_paths(false, 0, one("file:///tmp/R%C3%A9sum%C3%A9%20draft.txt")).unwrap(),
            DialogOutcome::Save(PathBuf::from("/tmp/Résumé draft.txt"))
        );
        assert_eq!(
            selected_paths(false, 1, HashMap::new()),
            Ok(DialogOutcome::Cancelled)
        );
        assert_eq!(
            selected_paths(false, 2, one("file:///tmp/must-not-be-used")),
            Ok(DialogOutcome::Closed)
        );
        assert_eq!(
            selected_paths(false, 3, HashMap::new()),
            Err(DialogError::InvalidResponse)
        );
        for uri in [
            "https://example.invalid/not-a-local-file",
            "file://elsewhere/tmp/foreign",
            "file:///tmp/extra?metadata",
            "file:///tmp/extra#metadata",
        ] {
            assert_eq!(
                selected_paths(false, 0, one(uri)),
                Err(DialogError::InvalidResponse)
            );
        }
        assert_eq!(
            selected_paths(false, 0, uri_details(vec![])),
            Err(DialogError::InvalidResponse)
        );
        let two = || {
            uri_details(vec![
                "file:///tmp/a%20one.txt".into(),
                "file:///tmp/b.txt".into(),
            ])
        };
        assert_eq!(
            selected_paths(true, 0, two()),
            Ok(DialogOutcome::Attachments(vec![
                "/tmp/a one.txt".into(),
                "/tmp/b.txt".into()
            ]))
        );
        assert_eq!(
            selected_paths(false, 0, two()),
            Err(DialogError::InvalidResponse)
        );
        assert_eq!(
            selected_paths(
                true,
                0,
                uri_details(vec![
                    "file:///tmp/a.txt".into(),
                    "file://elsewhere/tmp/b.txt".into(),
                ])
            ),
            Err(DialogError::InvalidResponse)
        );
        assert_eq!(save_name("../folder/Bad:name.txt"), "Badname.txt");
    }

    #[test]
    fn pending_dialog_blocks_reentry_even_after_its_context_is_invalidated() {
        let mut gate = DialogGate::default();
        assert!(gate.begin() && gate.is_open());
        assert!(!gate.begin());
        gate.invalidate();
        assert!(gate.is_open() && !gate.begin());
        assert!(!gate.finish() && !gate.is_open());
        assert!(gate.begin() && gate.finish());
    }

    #[test]
    fn dialog_context_rejects_queued_navigation_return_to_same_room_and_logout() {
        let mut view = crate::Snapshot {
            signed_in: true,
            epoch: 7,
            ..Default::default()
        };
        view.selection.room(Some("a".into()));
        let context = DialogContext {
            epoch: 7,
            intent: 3,
            selection: view.selection.clone(),
        };
        assert!(context.matches(&view, 3));
        assert!(!context.matches(&view, 4));
        view.signed_in = false;
        assert!(!context.matches(&view, 3));
        view.signed_in = true;
        view.epoch = 8;
        assert!(!context.matches(&view, 3));
        view.epoch = 7;
        view.selection.room(Some("b".into()));
        view.selection.room(Some("a".into()));
        assert!(!context.matches(&view, 3));
    }

    #[derive(Clone)]
    struct Fixture {
        calls: Arc<Mutex<Vec<(String, String, Option<String>)>>>,
    }

    impl Fixture {
        async fn respond(
            &self,
            kind: &str,
            parent: &str,
            title: &str,
            mut options: HashMap<String, OwnedValue>,
            header: zbus::message::Header<'_>,
            conn: &zbus::Connection,
        ) -> OwnedObjectPath {
            let sender = header
                .sender()
                .unwrap()
                .as_str()
                .trim_start_matches(':')
                .replace('.', "_");
            let token = String::try_from(options.remove("handle_token").unwrap()).unwrap();
            let request =
                OwnedObjectPath::try_from(format!("{DESKTOP}/request/{sender}/{token}")).unwrap();
            assert!(bool::try_from(options.remove("modal").unwrap()).unwrap());
            let save_name = options
                .remove("current_name")
                .map(|v| String::try_from(v).unwrap());
            if kind == "open" {
                assert!(bool::try_from(options.remove("multiple").unwrap()).unwrap());
            } else {
                assert!(!options.contains_key("multiple"));
            }
            self.calls.lock().unwrap().push((
                kind.to_owned(),
                parent.to_owned(),
                save_name.clone(),
            ));
            let (code, entries) = match (title, save_name.as_deref()) {
                ("Attach files", _) => (
                    0_u32,
                    uri_details(vec![
                        "file:///tmp/opened%20file.txt".into(),
                        "file:///tmp/R%C3%A9sum%C3%A9.txt".into(),
                    ]),
                ),
                ("Save attachment", Some("cancel.txt")) => (1_u32, HashMap::new()),
                ("Save attachment", Some("closed.txt")) => (2_u32, HashMap::new()),
                ("Save attachment", _) => (
                    0_u32,
                    uri_details(vec!["file:///tmp/selected%20save.txt".into()]),
                ),
                _ => unreachable!(),
            };
            // Send before the method reply to prove the client has subscribed
            // before asking the portal to open a dialog.
            conn.emit_signal(
                None::<&str>,
                request.as_str(),
                REQUEST,
                "Response",
                &(code, entries),
            )
            .await
            .unwrap();
            request
        }
    }

    #[zbus::interface(name = "org.freedesktop.portal.FileChooser")]
    impl Fixture {
        async fn open_file(
            &self,
            parent: &str,
            title: &str,
            options: HashMap<String, OwnedValue>,
            #[zbus(header)] header: zbus::message::Header<'_>,
            #[zbus(connection)] conn: &zbus::Connection,
        ) -> OwnedObjectPath {
            self.respond("open", parent, title, options, header, conn)
                .await
        }

        async fn save_file(
            &self,
            parent: &str,
            title: &str,
            options: HashMap<String, OwnedValue>,
            #[zbus(header)] header: zbus::message::Header<'_>,
            #[zbus(connection)] conn: &zbus::Connection,
        ) -> OwnedObjectPath {
            self.respond("save", parent, title, options, header, conn)
                .await
        }
    }

    #[tokio::test]
    #[ignore = "run only under a new dbus-run-session with no existing portal"]
    async fn portal_contract() {
        let fixture = Fixture {
            calls: Arc::new(Mutex::new(Vec::new())),
        };
        let _service = zbus::connection::Builder::session()
            .unwrap()
            .name(DESTINATION)
            .unwrap()
            .serve_at(DESKTOP, fixture.clone())
            .unwrap()
            .build()
            .await
            .unwrap();
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(3),
                choose("x11:abc".into(), Action::Attach(false))
            )
            .await
            .unwrap()
            .unwrap(),
            DialogOutcome::Attachments(vec![
                "/tmp/opened file.txt".into(),
                "/tmp/Résumé.txt".into()
            ])
        );
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(3),
                choose(
                    "x11:abc".into(),
                    Action::Save {
                        id: "fixture".into(),
                        name: "../résumé.txt".into()
                    }
                )
            )
            .await
            .unwrap()
            .unwrap(),
            DialogOutcome::Save(PathBuf::from("/tmp/selected save.txt"))
        );
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(3),
                choose(
                    "x11:abc".into(),
                    Action::Save {
                        id: "fixture".into(),
                        name: "cancel.txt".into(),
                    }
                ),
            )
            .await
            .unwrap()
            .unwrap(),
            DialogOutcome::Cancelled
        );
        assert_eq!(
            choose(
                "x11:abc".into(),
                Action::Save {
                    id: "fixture".into(),
                    name: "closed.txt".into()
                },
            )
            .await
            .unwrap(),
            DialogOutcome::Closed
        );
        // A reachable D-Bus bus without the desktop service is still an
        // unavailable portal, not an interaction that ended without a file.
        _service.release_name(DESTINATION).await.unwrap();
        assert_eq!(
            choose("x11:abc".into(), Action::Attach(false)).await,
            Err(DialogError::Unavailable)
        );
        let calls = &*fixture.calls.lock().unwrap();
        assert_eq!(
            calls,
            &[
                ("open".into(), "x11:abc".into(), None),
                ("save".into(), "x11:abc".into(), Some("résumé.txt".into())),
                ("save".into(), "x11:abc".into(), Some("cancel.txt".into())),
                ("save".into(), "x11:abc".into(), Some("closed.txt".into()))
            ]
        );
    }
}
