use super::*;
use serde_json::{Value, json};
use std::{cell::Cell, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_self_status_cannot_reopen_or_overwrite_another_account() {
    i_slint_backend_testing::init_no_event_loop();
    tokio::time::timeout(Duration::from_secs(5), async {
        let old = fixture("old", "dnd", false).await;
        let new = fixture("new", "away", true).await;
        let slot = ClientSlot::default();
        *slot.lock().unwrap() = Some((old.client.clone(), 1));
        let epoch = Rc::new(Cell::new(Some(1)));
        let displayed = epoch.clone();
        let ui = Postroom::new().unwrap();
        let panel = wire(&ui, Handle::current(), slot.clone(), move || {
            displayed.get()
        });
        assert!(panel.enter().is_some());
        let superseded = panel.begin(Request::Read).unwrap();
        let first_read = panel.state.borrow().job.clone().unwrap();
        old.arrived.await.unwrap();
        old.release.send(()).unwrap();
        // The old response is already complete but has not reached Slint.
        while !first_read.is_finished() {
            tokio::task::yield_now().await;
        }
        *slot.lock().unwrap() = Some((new.client.clone(), 2));
        epoch.set(Some(2));
        assert!(panel.enter().is_some());
        let current = panel.begin(Request::Read).unwrap();
        superseded.await;
        let global = ui.global::<Availability>();
        assert!(global.get_visible());
        assert!(global.get_busy());
        assert!(global.get_current().is_empty());
        new.arrived.await.unwrap();
        new.release.send(()).unwrap();
        current.await;
        assert_eq!(global.get_current(), "away");
        assert!(!global.get_busy());
        assert!(global.get_editable());
        // A denial clears the actionable snapshot and leaves a read-only
        // recovery path. It cannot show a requested value as current.
        let expected = panel.state.borrow().current.unwrap();
        panel
            .begin(Request::Apply {
                expected,
                selected: Presence::Offline,
            })
            .unwrap()
            .await;
        assert_eq!(global.get_feedback(), "write-denied");
        assert!(global.get_current().is_empty());
        assert!(!global.get_editable());
        old.task.await.unwrap();
        new.task.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_status_retires_an_unapplied_choice_before_the_next_write() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = Postroom::new().unwrap();
    let global = ui.global::<Availability>();
    let panel = wire(&ui, Handle::current(), ClientSlot::default(), || Some(1));
    // Feed the panel two confirmed reads, as on a self status_change event.
    for (index, status) in ["away", "away", "dnd"].into_iter().enumerate() {
        let source = fixture("viewer", status, false).await;
        source.release.send(()).unwrap();
        let updated = source.client.self_presence().await.unwrap();
        source.task.await.unwrap();
        panel.finish(&global, Request::Read, Ok(Reply::Status(updated)), false);
        assert_eq!(global.get_current(), status);
        match index {
            0 => global.set_selected("offline".into()),
            1 => assert_eq!(global.get_selected(), "offline"),
            _ => {
                assert!(global.get_selected().is_empty());
                assert_eq!(global.get_feedback(), "changed");
            }
        }
    }
}

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for workspace availability controls"]
fn compact_profile_opens_availability_and_keyboard_requires_apply() {
    use crate::AppearanceSettings;
    use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
    use slint::{PhysicalSize, platform::WindowEvent};

    i_slint_backend_testing::init_no_event_loop();
    for theme in ["light", "dark"] {
        let ui = Postroom::new().unwrap();
        slint::select_bundled_translation("en").unwrap();
        ui.window().set_size(PhysicalSize::new(640, 500));
        ui.set_signed_in(true);
        ui.set_account_label("Fixture account".into());
        ui.global::<AppearanceSettings>().set_theme(theme.into());
        ui.show().unwrap();
        ui.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));

        let global = ui.global::<Availability>();
        let weak = ui.as_weak();
        global.on_open(move || {
            let ui = weak.upgrade().unwrap();
            let global = ui.global::<Availability>();
            global.set_current("online".into());
            global.set_editable(true);
            global.set_visible(true);
        });
        let weak = ui.as_weak();
        global.on_close(move || {
            weak.upgrade()
                .unwrap()
                .global::<Availability>()
                .set_visible(false)
        });
        let applied = Rc::new(Cell::new(0));
        let count = applied.clone();
        global.on_apply(move || count.set(count.get() + 1));
        let frame = || mock_elapsed_time(Duration::from_millis(32));
        let button = |label: &str| {
            ElementHandle::find_by_accessible_label(&ui, label)
                .find(|item| item.accessible_role() == Some(AccessibleRole::Button))
        };
        let press = |text: &str| {
            ui.window()
                .dispatch_event(WindowEvent::KeyPressed { text: text.into() });
            ui.window()
                .dispatch_event(WindowEvent::KeyReleased { text: text.into() });
            frame();
        };
        button("Workspace menu")
            .unwrap()
            .invoke_accessible_default_action();
        frame();
        frame();
        press("\u{f700}"); // Up from Drafts to the existing profile slot.
        press("\n");
        frame();
        assert!(global.get_visible());
        let apply = button("Apply availability").unwrap();
        assert!(apply.absolute_position().y + apply.size().height <= 500.);
        press("\t"); // Online
        press("\t"); // Away
        press("\n");
        assert_eq!(global.get_selected(), "away");
        assert_eq!(global.get_current(), "online");
        assert_eq!(applied.get(), 0);
        for _ in 0..4 {
            press("\t");
        }
        press("\n");
        assert_eq!(applied.get(), 1);
        press("\u{1b}");
        frame();
        assert!(!global.get_visible());
        assert!(button("Change availability for Fixture account").is_some());
        press("\n"); // Focus returned to the profile opener.
        frame();
        assert!(global.get_visible());
        ui.hide().unwrap();
    }
}

struct Fixture {
    client: Client,
    arrived: oneshot::Receiver<()>,
    release: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

async fn fixture(id: &'static str, status: &'static str, deny_write: bool) -> Fixture {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}/", listener.local_addr().unwrap());
    let (reached, arrived) = oneshot::channel();
    let (release, held) = oneshot::channel();
    let task = tokio::spawn(async move {
        for _ in 0..2 {
            let (socket, _) = listener.accept().await.unwrap();
            let (path, socket) = request(socket).await;
            assert_eq!(path, "GET /api/v4/users/me HTTP/1.1");
            respond(socket, "200 OK", json!({"id":id,"username":id})).await;
        }
        let (socket, _) = listener.accept().await.unwrap();
        let (path, socket) = request(socket).await;
        assert_eq!(path, format!("GET /api/v4/users/{id}/status HTTP/1.1"));
        reached.send(()).unwrap();
        held.await.unwrap();
        let value = json!({"user_id":id,"status":status,"manual":true,"dnd_end_time":0});
        respond(socket, "200 OK", value.clone()).await;
        if deny_write {
            let (socket, _) = listener.accept().await.unwrap();
            let (path, socket) = request(socket).await;
            assert_eq!(path, "GET /api/v4/users/me HTTP/1.1");
            respond(socket, "200 OK", json!({"id":id,"username":id})).await;
            let (socket, _) = listener.accept().await.unwrap();
            let (path, socket) = request(socket).await;
            assert_eq!(path, format!("GET /api/v4/users/{id}/status HTTP/1.1"));
            respond(socket, "200 OK", value).await;
            let (socket, _) = listener.accept().await.unwrap();
            let (path, socket) = request(socket).await;
            assert_eq!(path, format!("PUT /api/v4/users/{id}/status HTTP/1.1"));
            respond(socket, "403 Forbidden", json!({})).await;
        }
    });
    let client = Client::resume(&uri, "synthetic-token").await.unwrap();
    Fixture {
        client,
        arrived,
        release,
        task,
    }
}

async fn request(socket: TcpStream) -> (String, BufReader<TcpStream>) {
    let mut socket = BufReader::new(socket);
    let mut path = String::new();
    socket.read_line(&mut path).await.unwrap();
    let mut length = 0;
    loop {
        let mut header = String::new();
        assert!(socket.read_line(&mut header).await.unwrap() > 0);
        if header == "\r\n" {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap();
        }
    }
    let mut payload = vec![0; length];
    socket.read_exact(&mut payload).await.unwrap();
    (path.trim_end().into(), socket)
}

async fn respond(mut socket: BufReader<TcpStream>, status: &str, body: Value) {
    let body = body.to_string();
    let response = format!(
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len(),
    );
    socket.write_all(response.as_bytes()).await.unwrap();
}
