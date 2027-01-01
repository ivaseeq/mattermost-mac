use super::super::{
    Command, Controller, Error, Job, LiveEvent, Navigation, Snapshot, Team, Visibility,
    send_tests::{ROOM, USER, WAIT, credentials, finish, json_reply, request, sending_controller},
};
use crate::workspace::{Destination, Draft, Selection};
use crate::{AccountRow, Accounts, PostRow, Postroom, Ui};
use futures_util::{SinkExt, StreamExt};
use i_slint_backend_testing::{AccessibleRole, ElementHandle};
use local_state::LocalState;
use serde_json::{Value, json};
use slint::{
    ComponentHandle, Model, ModelRc, PhysicalSize, VecModel,
    platform::{
        Platform, WindowAdapter,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    },
};
use std::{rc::Rc, sync::Arc};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
    sync::mpsc,
    time::timeout,
};
use tokio_tungstenite::{
    WebSocketStream, accept_hdr_async,
    tungstenite::{
        Message,
        handshake::server::{Request, Response},
    },
};

struct Screen(Rc<MinimalSoftwareWindow>);

impl Platform for Screen {
    fn create_window_adapter(
        &self,
    ) -> std::result::Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

#[tokio::test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered controls"]
async fn reconnect_preserves_rendered_channel_editor_after_transport_loss() {
    run(false, None).await;
}

#[tokio::test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered controls"]
async fn reconnect_managed_editor_writes_locally_until_view_is_ready() {
    run(true, None).await;
}

#[tokio::test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered controls"]
async fn reconnect_local_editor_401_retires_frame_with_last_pending_input() {
    run(true, Some(401)).await;
}

#[tokio::test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered controls"]
async fn reconnect_local_editor_403_retires_frame_and_preserves_accepted_input() {
    run(true, Some(403)).await;
}

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered controls"]
fn reconnect_accounts_escape_preserves_both_pending_editors() {
    use i_slint_backend_testing::mock_elapsed_time;
    use i_slint_core::{accessibility::AccessibleStringProperty, window::WindowInner};
    use slint::platform::{Key, WindowEvent};
    use std::time::Duration;

    i_slint_backend_testing::init_no_event_loop();
    for (language, accounts, close, reply_label) in [
        ("en", "Accounts", "Close accounts", "Reply message"),
        (
            "ru",
            "Учётные записи",
            "Закрыть список учётных записей",
            "Ответ в треде",
        ),
    ] {
        let ui = Postroom::new().unwrap();
        slint::select_bundled_translation("en").unwrap();
        let wide = PhysicalSize::new(1180, 740);
        let compact = PhysicalSize::new(640, 500);
        ui.window().set_size(wide);
        ui.show().unwrap();
        ui.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        let state = Ui::default();
        let navigation = Navigation::default();
        let visibility = Visibility::default();
        let (commands, mut edits) = mpsc::unbounded_channel();
        crate::wire_callbacks(&ui, &state, &commands, &navigation, &visibility);
        let render = |view| {
            crate::render(&ui, &state, &navigation, &visibility, Arc::new(view));
            mock_elapsed_time(Duration::from_millis(32));
        };
        let focused_item = || {
            WindowInner::from_pub(ui.window())
                .focus_item
                .borrow()
                .upgrade()
        };
        let focus = || {
            focused_item()
                .and_then(|item| item.accessible_string_property(AccessibleStringProperty::Label))
                .unwrap_or_default()
        };
        let press = |key: Key| {
            let text: slint::SharedString = key.into();
            ui.window()
                .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            ui.window()
                .dispatch_event(WindowEvent::KeyReleased { text });
            mock_elapsed_time(Duration::from_millis(32));
        };
        let original = Snapshot {
            epoch: 5,
            signed_in: true,
            post_access_online: true,
            selection: Selection {
                team: "team".into(),
                room: Some(ROOM.into()),
                root: Some("root".into()),
                ..Selection::default()
            },
            draft: Draft {
                text: "Channel saved".into(),
                edit: 1,
            },
            reply_draft: Draft {
                text: "Reply saved".into(),
                edit: 2,
            },
            ..Snapshot::default()
        };
        let channel = original.selection.destination(false).unwrap();
        let reply = original.selection.destination(true).unwrap();
        render(original.clone());
        find_editor(&ui)
            .unwrap()
            .set_accessible_value("Channel pending");
        find_compose_editor(&ui, true)
            .unwrap()
            .set_accessible_value("Reply pending");
        let pending = state.lock().unwrap().pending.clone();
        assert_eq!(pending[&channel].text, "Channel pending");
        assert_eq!(pending[&reply].text, "Reply pending");

        slint::select_bundled_translation(language).unwrap();
        ui.window().set_size(compact);
        assert_eq!(ui.window().size(), compact);
        let account_row = "Fixture · @fixture · http://127.0.0.1:32123/";
        ui.global::<Accounts>()
            .set_rows(ModelRc::new(VecModel::from(vec![AccountRow {
                key: "a".into(),
                label: "Fixture".into(),
                login: "fixture".into(),
                server: "http://127.0.0.1:32123/".into(),
                remembered: true,
                active: true,
                ..AccountRow::default()
            }])));
        let reconnect = Snapshot {
            epoch: original.epoch,
            signed_in: true,
            status: "Reconnecting…".into(),
            error: Error::Transport.to_string(),
            workspace_withheld: true,
            local_editor: Some((reply.clone(), original.reply_draft.clone())),
            ..Snapshot::default()
        };
        render(reconnect.clone());
        let button = ElementHandle::find_by_accessible_label(&ui, accounts)
            .find(|element| element.accessible_role() == Some(AccessibleRole::Button))
            .expect("localized reconnect Accounts button");
        let point = button.absolute_position();
        let size = button.size();
        assert!(point.x >= 0. && point.y >= 0. && size.width > 0. && size.height > 0.);
        assert!(point.x + size.width <= 640. && point.y + size.height <= 500.);
        assert_eq!(focus(), reply_label);
        for _ in 0..8 {
            if focus() == accounts {
                break;
            }
            press(Key::Tab);
        }
        assert_eq!(focus(), accounts);
        let opener = focused_item().unwrap();
        press(Key::Return);
        assert!(ui.get_accounts_open());
        assert_eq!(focus(), close);
        for _ in 0..8 {
            if focus() == account_row {
                break;
            }
            press(Key::Tab);
            assert_ne!(focus(), accounts);
            assert_ne!(focus(), reply_label);
        }
        assert_eq!(focus(), account_row);
        render(reconnect);
        assert_eq!(focus(), account_row);
        let panel_focus = focused_item().unwrap();
        button.invoke_accessible_default_action();
        mock_elapsed_time(Duration::from_millis(32));
        assert!(ui.get_accounts_open());
        assert!(
            focused_item() == Some(panel_focus),
            "AX Press moved focus outside Accounts"
        );
        assert_eq!(button.accessible_enabled(), Some(false));
        press(Key::Escape);
        assert!(!ui.get_accounts_open());
        assert!(
            focused_item() == Some(opener),
            "focus did not return to the opener"
        );
        assert_eq!(focus(), accounts);
        assert_eq!(ui.get_local_draft().as_str(), "Reply pending");
        press(Key::Tab);
        assert_eq!(focus(), reply_label);
        assert!(!ui.get_channel_readable());
        assert!(!ui.get_notification_thread_readable());
        assert_eq!(state.lock().unwrap().pending, pending);

        slint::select_bundled_translation("en").unwrap();
        ui.window().set_size(wide);
        render(original.clone());
        assert_eq!(ui.get_draft().as_str(), "Channel pending");
        assert_eq!(ui.get_reply_draft().as_str(), "Reply pending");
        let state = state.lock().unwrap();
        assert_eq!(state.view.selection, original.selection);
        assert_eq!(state.view.epoch, original.epoch);
        assert_eq!(state.pending, pending);
        for target in [channel, reply] {
            let Command::Edit(epoch, key, draft) = edits.try_recv().unwrap() else {
                panic!("unexpected command from Accounts cancellation");
            };
            assert_eq!(epoch, original.epoch);
            assert_eq!(key, target);
            assert_eq!(draft, pending[&target]);
        }
        assert!(edits.try_recv().is_err());
        drop(state);
        ui.hide().unwrap();
    }
}

#[tokio::test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered controls"]
async fn reconnect_thread_401_with_channel_transport_failure_keeps_both_pending_edits() {
    run_combined_thread_failure(401).await;
}

#[tokio::test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered controls"]
async fn reconnect_thread_403_with_channel_transport_failure_closes_only_reply() {
    run_combined_thread_failure(403).await;
}

#[tokio::test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered controls"]
async fn reconnect_thread_404_with_channel_transport_failure_closes_only_reply() {
    run_combined_thread_failure(404).await;
}

async fn run_combined_thread_failure(status: u16) {
    let screen = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Screen(screen.clone()))).unwrap();
    timeout(WAIT * 4, combined_thread_failure(screen, status))
        .await
        .expect("combined thread failure fixture stalled");
}

async fn combined_thread_failure(screen: Rc<MinimalSoftwareWindow>, status: u16) {
    const ROOT: &str = "open-root";
    const CHANNEL_BASE: &str = "Channel on disk";
    const REPLY_BASE: &str = "Reply on disk";
    const CHANNEL_PENDING: &str = "Last input in the channel";
    const REPLY_PENDING: &str = "Last input in the reply";
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}/", server.local_addr().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let open = || LocalState::open_at(dir.path(), &address, USER).unwrap();
    open().set_draft(ROOM, None, CHANNEL_BASE).unwrap();
    open().set_draft(ROOM, Some(ROOT), REPLY_BASE).unwrap();
    let (mut controller, ()) = tokio::join!(sending_controller(&address, open), async {
        let (mut stream, _) = server.accept().await.unwrap();
        assert_eq!(
            request(&mut stream).await.0,
            "GET /api/v4/users/me HTTP/1.1"
        );
        json_reply(stream, json!({"id": USER, "username": "fixture"})).await;
    });
    controller.managed_runtime = true;
    controller.live_online = true;
    controller.connected = true;
    controller.workspace.selection.team = "test-team".into();
    controller.workspace.teams.push(Team {
        id: "test-team".into(),
        name: "Fixture Team".into(),
    });
    controller.workspace.select_thread(Some(ROOT.into()));
    controller.ensure_editors();
    let selection = controller.workspace.selection.clone();
    let room = selection.destination(false).unwrap();
    let reply = selection.destination(true).unwrap();
    let root = super::super::tests::history_post(ROOT, 1, ROOM);
    controller.install_view(
        selection,
        Ok((vec![root.clone()], false)),
        Some(Ok(vec![root])),
    );
    assert!(controller.foreground_ready());

    let client = controller.client.clone().unwrap();
    let handle: local_state::SessionHandle = serde_json::from_value(json!({
        "account": "1".repeat(64), "generation": "2".repeat(64),
    }))
    .unwrap();
    let profile =
        credentials::SharedProfile::new(vec![(handle.clone(), credentials::verified(&client))]);
    profile.scope(async {
        controller.session = Some(super::fixture_remembered_binding(&client, &handle));
        profile.set_catalog_available(false);
        screen.set_size(PhysicalSize::new(1180, 740));
        let ui = Postroom::new().unwrap();
        slint::select_bundled_translation("en").unwrap();
        ui.set_posts(ModelRc::new(VecModel::<PostRow>::default()));
        ui.set_replies(ModelRc::new(VecModel::<PostRow>::default()));
        ui.show().unwrap();
        let state = Ui::default();
        state.lock().unwrap().draft_display = controller.draft_display.clone();
        let (commands, mut edits) = mpsc::unbounded_channel();
        let navigation = controller.navigation.clone();
        crate::wire_callbacks(&ui, &state, &commands, &navigation, &controller.visibility);
        let render = |controller: &Controller| {
            crate::render(&ui, &state, &navigation, &controller.visibility,
                Arc::new(controller.foreground_snapshot()));
            slint::platform::update_timers_and_animations();
        };
        render(&controller);
        assert!(find_compose_editor(&ui, true).is_some());
        find_editor(&ui).unwrap().set_accessible_value(CHANNEL_PENDING);
        let queued_channel = edits.try_recv().unwrap();
        assert!(controller.live_event(Some(LiveEvent::Disconnected)));
        render(&controller);
        assert!(find_editor(&ui).is_none());
        assert_eq!(controller.foreground_snapshot().local_editor.as_ref().unwrap().0, reply);
        find_compose_editor(&ui, true).unwrap().set_accessible_value(REPLY_PENDING);
        let queued_reply = edits.try_recv().unwrap();

        assert_eq!(controller.workspace.drafts.entries[&room].text, CHANNEL_BASE);
        assert_eq!(controller.workspace.drafts.entries[&reply].text, REPLY_BASE);
        controller.refresh_view();
        let mut saw_history = false;
        let mut saw_thread = false;
        for _ in 0..2 {
            let (mut stream, _) = server.accept().await.unwrap();
            let (line, body) = request(&mut stream).await;
            assert!(body.is_empty());
            if line == format!("GET /api/v4/posts/{ROOT}/thread HTTP/1.1") {
                assert!(!saw_thread);
                saw_thread = true;
                stream.write_all(
                    format!("HTTP/1.1 {status} Rejected\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").as_bytes(),
                ).await.unwrap();
            } else {
                assert_eq!(
                    line,
                    format!("GET /api/v4/channels/{ROOM}/posts?per_page=60&collapsedThreads=true HTTP/1.1")
                );
                assert!(!saw_history);
                saw_history = true;
            }
            // History receives EOF without an HTTP response.
        }
        assert!(saw_history && saw_thread);
        let job = controller.jobs.join_next().await.unwrap().unwrap();
        assert!(matches!(&job, Job::View { posts: Err(Error::Transport), replies: Some(Err(error)), .. }
            if error.status() == Some(status)));
        controller.complete(job);
        render(&controller);
        assert!(find_compose_editor(&ui, true).is_none());
        assert!(ui.get_local_draft().is_empty());
        if status == 401 {
            assert!(!ui.get_signed_in());
            for queued in [queued_channel, queued_reply] {
                controller.foreground_command(queued).await;
            }
            assert!(controller.save_expired_drafts());
            let [retained] = &controller.retained_draft_inputs[..] else {
                panic!("expected both pending edits in one expired owner");
            };
            assert!(retained.binding.matches_identity(&address, USER));
            assert_eq!(retained.edits.len(), 2);
            assert_eq!(retained.edits[&room].text, CHANNEL_PENDING);
            assert_eq!(retained.edits[&reply].text, REPLY_PENDING);
            assert_eq!(open().try_draft(ROOM, None).unwrap(), CHANNEL_BASE);
            assert_eq!(open().try_draft(ROOM, Some(ROOT)).unwrap(), REPLY_BASE);
        } else {
            assert!(ui.get_signed_in());
            assert_eq!(controller.workspace.selection.room.as_deref(), Some(ROOM));
            assert!(controller.workspace.selection.root.is_none());
            assert!(!controller.denied.contains_key(ROOM));
            for queued in [queued_channel, queued_reply] {
                controller.foreground_command(queued).await;
            }
            assert!(controller.writer.as_ref().unwrap().fence());
            assert_eq!(open().try_draft(ROOM, None).unwrap(), CHANNEL_PENDING);
            assert_eq!(open().try_draft(ROOM, Some(ROOT)).unwrap(), REPLY_PENDING);
            let (stream, _) = server.accept().await.unwrap();
            answer_history(history_request(stream).await, "fresh-channel").await;
            accept_membership(&server).await;
            finish(&mut controller).await;
            render(&controller);
            assert!(controller.foreground_ready());
            assert_eq!(ui.get_draft().as_str(), CHANNEL_PENDING);
            assert!(find_editor(&ui).is_some());
            assert!(find_compose_editor(&ui, true).is_none());
        }
        assert!(open().pending_sends().unwrap().is_empty());
        controller.stop_jobs_for_exit().await;
        ui.hide().unwrap();
    }).await;
}

async fn run(managed: bool, failure: Option<u16>) {
    let screen = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Screen(screen.clone()))).unwrap();
    timeout(WAIT * 4, exercise(screen, managed, failure))
        .await
        .expect("reconnect fixture stalled");
}

async fn exercise(screen: Rc<MinimalSoftwareWindow>, managed: bool, failure: Option<u16>) {
    const BEFORE: &str = "Exact unsent draft · before outage";
    const OFFLINE: &str = "Exact unsent draft · edited offline";
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}/", server.local_addr().unwrap());
    let scratch = tempfile::tempdir().unwrap();
    let open = || LocalState::open_at(scratch.path(), &address, USER).unwrap();
    let (mut controller, ()) = tokio::join!(sending_controller(&address, open), async {
        let (mut stream, _) = server.accept().await.unwrap();
        assert_eq!(
            request(&mut stream).await.0,
            "GET /api/v4/users/me HTTP/1.1"
        );
        json_reply(stream, json!({"id": USER, "username": "fixture"})).await;
    });
    controller.managed_runtime = managed;
    controller.workspace.selection.team = "test-team".into();
    controller.workspace.teams.push(Team {
        id: "test-team".into(),
        name: "Fixture Team".into(),
    });
    let selection = controller.workspace.selection.clone();
    let key = selection.destination(false).unwrap();
    let mut feed = controller.client.as_ref().unwrap().subscribe();
    let (stream, _) = server.accept().await.unwrap();
    let first_socket = open_feed(stream).await;
    assert_eq!(feed.recv().await, Some(LiveEvent::Connected));
    assert!(controller.live_event(Some(LiveEvent::Connected)));
    controller.refresh_view();
    let (stream, _) = server.accept().await.unwrap();
    answer_history(history_request(stream).await, "cached").await;
    if managed {
        accept_membership(&server).await;
    }
    finish(&mut controller).await;

    let ui = Postroom::new().unwrap();
    slint::select_bundled_translation("en").unwrap();
    ui.set_posts(ModelRc::new(VecModel::<PostRow>::default()));
    ui.set_replies(ModelRc::new(VecModel::<PostRow>::default()));
    let wide = PhysicalSize::new(1180, 740);
    let compact = PhysicalSize::new(640, 500);
    screen.set_size(wide);
    ui.show().unwrap();
    let state = Ui::default();
    state.lock().unwrap().draft_display = controller.draft_display.clone();
    let navigation = controller.navigation.clone();
    let (commands, mut edits) = mpsc::unbounded_channel();
    crate::wire_callbacks(&ui, &state, &commands, &navigation, &controller.visibility);
    let render = |controller: &Controller| {
        crate::render(
            &ui,
            &state,
            &navigation,
            &controller.visibility,
            Arc::new(if managed {
                controller.foreground_snapshot()
            } else {
                controller.snapshot()
            }),
        );
    };
    render(&controller);
    assert_eq!(ui.get_status_text().as_str(), "Connected");
    editor(&ui, wide, "").set_accessible_value(BEFORE);
    let before_edit = accept_edit(&mut controller, &mut edits, &key, BEFORE).await;

    // The server has received the REST request but withholds its response
    // until after the socket closes and the offline frame is rendered.
    controller.refresh_view();
    let (stream, _) = server.accept().await.unwrap();
    let held = history_request(stream).await;
    drop(first_socket);
    assert_eq!(feed.recv().await, Some(LiveEvent::Disconnected));
    assert!(controller.live_event(Some(LiveEvent::Disconnected)));
    assert!(controller.view_ready.is_none());
    assert!(matches!(controller.jobs.join_next().await, Some(Err(error)) if error.is_cancelled()));
    assert_eq!(controller.workspace.selection, selection);
    assert_eq!(controller.snapshot().draft.edit, before_edit);
    assert_eq!(controller.snapshot().draft.text, BEFORE);
    assert_offline_frame("", &controller, &render, &ui, wide, BEFORE);
    drop(held);

    // The pilot relay closes raw TCP streams. Exercise complete transport
    // failures on history AND directory reads, including the rendered error.
    // Keep a queued WebSocket handshake separate from the REST connections.
    let mut reconnect = None;
    controller.refresh_view();
    drop(history_request(accept_rest(&server, &mut reconnect).await).await);
    let job = controller.jobs.join_next().await.unwrap().unwrap();
    assert!(matches!(
        &job,
        Job::View {
            posts: Err(Error::Transport),
            ..
        }
    ));
    controller.complete(job);
    let transport_error = Error::Transport.to_string();
    assert_offline_frame(&transport_error, &controller, &render, &ui, wide, BEFORE);

    controller.refresh_directory();
    let mut directory = accept_rest(&server, &mut reconnect).await;
    let (line, body) = request(&mut directory).await;
    assert_eq!(line, "GET /api/v4/users/me/teams HTTP/1.1");
    assert!(body.is_empty());
    drop(directory);
    let job = controller.jobs.join_next().await.unwrap().unwrap();
    assert!(matches!(&job, Job::Directory(_, _, Err(Error::Transport))));
    controller.complete(job);
    assert_offline_frame(&transport_error, &controller, &render, &ui, wide, BEFORE);

    screen.set_size(compact);
    editor(&ui, compact, BEFORE).set_accessible_value(OFFLINE);
    if managed {
        render(&controller);
        editor(&ui, compact, OFFLINE);
        assert_eq!(controller.snapshot().draft.text, BEFORE);
    }
    let edit = accept_edit(&mut controller, &mut edits, &key, OFFLINE).await;
    assert!(edit > before_edit);
    let latest = OFFLINE;
    assert_offline_frame(&transport_error, &controller, &render, &ui, compact, latest);
    if managed {
        ui.invoke_send_post(latest.into());
        assert!(edits.try_recv().is_err(), "local mode cannot enqueue Send");
    }
    if let Some(status) = failure {
        let client = controller.client.clone().unwrap();
        let handle: local_state::SessionHandle = serde_json::from_value(json!({
            "account": "1".repeat(64), "generation": "2".repeat(64),
        }))
        .unwrap();
        let profile =
            credentials::SharedProfile::new(vec![(handle.clone(), credentials::verified(&client))]);
        profile.scope(async {
            controller.session = Some(super::fixture_remembered_binding(&client, &handle));
            profile.set_catalog_available(false);
            const LAST: &str = "Last local edit awaiting the worker";
            editor(&ui, compact, latest).set_accessible_value(LAST);
            let queued = edits.try_recv().unwrap();
            let Command::Edit(source_epoch, source, draft) = &queued else {
                panic!("local callback did not queue a text edit");
            };
            assert_eq!(source, &key);
            assert_eq!(draft.text, LAST);
            assert!(draft.edit > edit);
            if status == 403 {
                controller
                    .foreground_command(Command::Edit(*source_epoch, source.clone(), draft.clone()))
                    .await;
            }
            controller.refresh_view();
            let mut denied = history_request(accept_rest(&server, &mut reconnect).await).await;
            denied
                .write_all(
                    format!("HTTP/1.1 {status} Rejected\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").as_bytes(),
                )
                .await
                .unwrap();
            drop(denied);
            finish(&mut controller).await;
            render(&controller);
            slint::platform::update_timers_and_animations();
            assert!(!ui.get_local_editor());
            assert!(ui.get_local_draft().is_empty());
            assert!(find_editor(&ui).is_none());
            if status == 401 {
                assert!(!ui.get_signed_in());
                assert_ne!(controller.epoch, *source_epoch);
                assert!(controller.save_expired_drafts());
                assert_eq!(controller.retained_draft_inputs.len(), 1);
                assert_eq!(&controller.retained_draft_inputs[0].edits[&key], draft);
                    controller
                        .foreground_command(Command::Edit(*source_epoch, source.clone(), draft.clone()))
                        .await;
                assert!(controller.snapshot().local_editor.is_none());
                    assert_eq!(&controller.retained_draft_inputs[0].edits[&key], draft);
                    assert_eq!(open().try_draft(ROOM, None).unwrap(), latest);
            } else {
                assert!(ui.get_signed_in());
                assert!(controller.denied.contains_key(ROOM));
                assert!(controller.writer.as_ref().unwrap().fence());
                assert_eq!(open().try_draft(ROOM, None).unwrap(), LAST);
            }
            ui.invoke_change_local_draft("obsolete after refusal".into());
            assert!(edits.try_recv().is_err());
            assert!(open().pending_sends().unwrap().is_empty());
            drop(feed);
            controller.stop_jobs_for_exit().await;
            ui.hide().unwrap();
        }).await;
        return;
    }

    // A real HTTP status is a control for the same UI after a different
    // outcome at the protocol boundary.
    controller.refresh_view();
    let mut unavailable = history_request(accept_rest(&server, &mut reconnect).await).await;
    unavailable
        .write_all(
            b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
        )
        .await
        .unwrap();
    drop(unavailable);
    let job = controller.jobs.join_next().await.unwrap().unwrap();
    let Job::View {
        posts: Err(http_error),
        ..
    } = &job
    else {
        panic!("fixture did not return an HTTP error to the view");
    };
    assert_eq!(http_error.status(), Some(503));
    let notice = http_error.to_string();
    assert_ne!(notice, transport_error);
    controller.complete(job);
    assert_offline_frame(&notice, &controller, &render, &ui, compact, latest);

    let stream = match reconnect {
        Some(stream) => stream,
        None => server.accept().await.unwrap().0,
    };
    let second_socket = open_feed(stream).await;
    assert_eq!(feed.recv().await, Some(LiveEvent::Connected));
    assert!(controller.live_event(Some(LiveEvent::Connected)));
    render(&controller);
    assert_eq!(ui.get_status_text().as_str(), "Connected");
    if managed {
        assert!(ui.get_workspace_withheld(), "WS is not a membership proof");
        editor(&ui, compact, latest);
    }
    controller.refresh_view();
    let (stream, _) = server.accept().await.unwrap();
    answer_history(history_request(stream).await, "fresh").await;
    if managed {
        let proof = membership_request(&server).await;
        assert!(!controller.foreground_ready());
        assert!(controller.foreground_snapshot().local_editor.is_some());
        json_reply(proof, json!({"channel_id": ROOM, "user_id": USER})).await;
    }
    finish(&mut controller).await;
    render(&controller);
    assert_eq!(controller.workspace.selection, selection);
    assert_eq!(controller.snapshot().draft.edit, edit);
    assert_eq!(controller.snapshot().draft.text, latest);
    assert_eq!(ui.get_status_text().as_str(), "Connected");
    assert!(ui.get_reader_access());
    assert!(!ui.get_workspace_withheld());
    assert!(ui.get_error_text().is_empty());
    assert_eq!(ui.get_posts().row_data(0).unwrap().id.as_str(), "fresh");
    editor(&ui, compact, latest);
    if managed {
        ui.invoke_change_local_draft("obsolete after recovery".into());
        assert!(edits.try_recv().is_err());
        editor(&ui, compact, latest);
    }
    assert!(controller.writer.as_ref().unwrap().fence());
    assert_eq!(open().try_draft(ROOM, None).unwrap(), latest);
    assert!(open().pending_sends().unwrap().is_empty());
    assert!(
        edits.try_recv().is_err(),
        "render queued an unexpected command"
    );
    if managed {
        assert!(controller.live_event(Some(LiveEvent::Disconnected)));
        let queued_frame = controller.foreground_snapshot();
        assert!(queued_frame.local_editor.is_some());
        navigation.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        crate::render(
            &ui,
            &state,
            &navigation,
            &controller.visibility,
            Arc::new(queued_frame),
        );
        slint::platform::update_timers_and_animations();
        assert!(ui.get_workspace_withheld());
        assert!(ui.get_local_draft().is_empty());
        assert!(find_editor(&ui).is_none());
        assert_eq!(ui.get_posts().row_count(), 0);
        assert!(controller.foreground_snapshot().local_editor.is_none());
        controller.revoke_room(ROOM);
        assert!(controller.reconnect_editor.is_none());
        assert!(controller.foreground_snapshot().local_editor.is_none());
        assert_eq!(open().try_draft(ROOM, None).unwrap(), latest);
    }
    drop(feed);
    drop(second_socket);
    controller.stop_jobs_for_exit().await;
    // Every accepted request was an exact GET or a WebSocket handshake.
    // After quiescence even an unconsumed request fails the test.
    assert!(
        matches!(server.into_std().unwrap().accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
    );
    ui.hide().unwrap();
}

fn assert_offline_frame(
    notice: &str,
    controller: &Controller,
    render: &impl Fn(&Controller),
    ui: &Postroom,
    size: PhysicalSize,
    text: &str,
) {
    render(controller);
    assert!(ui.get_signed_in());
    assert!(!ui.get_busy());
    assert_eq!(ui.get_status_text().as_str(), "Reconnecting…");
    assert_eq!(ui.get_error_text().as_str(), notice);
    assert!(!ui.get_reader_access());
    let full = controller.snapshot();
    assert_eq!(full.selection.room.as_deref(), Some(ROOM));
    assert_eq!(full.draft.text, text);
    if controller.managed_runtime {
        slint::platform::update_timers_and_animations();
        let pixels = ui.window().take_snapshot().unwrap();
        assert_eq!((pixels.width(), pixels.height()), (size.width, size.height));
        assert!(ui.get_selected_room().is_empty());
        assert!(ui.get_draft().is_empty());
        assert_eq!(ui.get_posts().row_count(), 0);
        assert!(controller.slot.lock().unwrap().is_none());
        assert!(controller.visibility.lock().unwrap().is_none());
        editor(ui, size, text);
    } else {
        assert_eq!(ui.get_selected_room().as_str(), ROOM);
        assert_eq!(ui.get_posts().row_data(0).unwrap().id.as_str(), "cached");
        editor(ui, size, text);
    }
}

async fn accept_rest(server: &TcpListener, reconnect: &mut Option<TcpStream>) -> TcpStream {
    loop {
        let (stream, _) = server.accept().await.unwrap();
        let mut prefix = [0; 128];
        let websocket = loop {
            let len = stream.peek(&mut prefix).await.unwrap();
            assert_ne!(len, 0, "unexpected empty fixture connection");
            if let Some(end) = prefix[..len].windows(2).position(|bytes| bytes == b"\r\n") {
                break &prefix[..end] == b"GET /api/v4/websocket HTTP/1.1";
            }
            assert!(len < prefix.len(), "fixture request line too long");
            tokio::task::yield_now().await;
        };
        if !websocket {
            return stream;
        }
        assert!(
            reconnect.replace(stream).is_none(),
            "extra WebSocket handshake"
        );
    }
}

async fn open_feed(stream: TcpStream) -> WebSocketStream<TcpStream> {
    let mut socket = accept_hdr_async(stream, |request: &Request, response: Response| {
        assert_eq!(request.method().as_str(), "GET");
        assert_eq!(request.uri().path(), "/api/v4/websocket");
        assert_eq!(request.headers()["authorization"], "Bearer synthetic-token");
        Ok(response)
    })
    .await
    .unwrap();
    let Some(Ok(Message::Text(challenge))) = socket.next().await else {
        panic!("fixture did not get a WebSocket authentication challenge");
    };
    let challenge: Value = serde_json::from_str(challenge.as_str()).unwrap();
    assert_eq!(challenge["action"], "authentication_challenge");
    socket
        .send(Message::Text(r#"{"event":"hello"}"#.into()))
        .await
        .unwrap();
    socket
}

async fn history_request(mut stream: TcpStream) -> TcpStream {
    let (line, body) = request(&mut stream).await;
    assert_eq!(
        line,
        format!("GET /api/v4/channels/{ROOM}/posts?per_page=60&collapsedThreads=true HTTP/1.1")
    );
    assert!(body.is_empty());
    stream
}

async fn answer_history(stream: TcpStream, id: &str) {
    json_reply(
        stream,
        json!({
            "order": [id],
            "posts": {(id): {
                "id": id, "channel_id": ROOM, "user_id": USER, "root_id": "",
                "message": "Fixture history", "create_at": 1, "update_at": 1,
            }},
        }),
    )
    .await;
}

async fn membership_request(server: &TcpListener) -> TcpStream {
    let (mut stream, _) = server.accept().await.unwrap();
    let (line, body) = request(&mut stream).await;
    assert_eq!(
        line,
        format!("GET /api/v4/channels/{ROOM}/members/{USER} HTTP/1.1")
    );
    assert!(body.is_empty());
    stream
}

async fn accept_membership(server: &TcpListener) {
    let stream = membership_request(server).await;
    json_reply(stream, json!({"channel_id": ROOM, "user_id": USER})).await;
}

fn find_editor(ui: &Postroom) -> Option<ElementHandle> {
    find_compose_editor(ui, false)
}

fn find_compose_editor(ui: &Postroom, reply: bool) -> Option<ElementHandle> {
    let (label, id) = if reply {
        ("Reply message", "reply-draft-editor")
    } else {
        ("Message", "channel-draft-editor")
    };
    let mut found = ElementHandle::find_by_accessible_label(ui, label).filter(|item| {
        item.accessible_role() == Some(AccessibleRole::TextInput)
            && item
                .accessible_id()
                .is_some_and(|found| found.as_str() == id)
    });
    let editor = found.next();
    assert!(found.next().is_none(), "duplicate channel draft editor");
    editor
}

fn editor(ui: &Postroom, size: PhysicalSize, text: &str) -> ElementHandle {
    slint::platform::update_timers_and_animations();
    let pixels = ui.window().take_snapshot().unwrap();
    assert_eq!((pixels.width(), pixels.height()), (size.width, size.height));
    let body = if ui.get_workspace_withheld() {
        ui.get_local_draft()
    } else {
        ui.get_draft()
    };
    assert_eq!(body.as_str(), text, "Slint draft property");
    let editor = find_editor(ui).expect("channel draft editor missing from Slint element tree");
    assert_eq!(editor.accessible_enabled(), Some(true), "editor disabled");
    assert_eq!(
        editor.accessible_read_only(),
        Some(false),
        "editor read-only"
    );
    let p = editor.absolute_position();
    let extent = editor.size();
    assert!(
        extent.width > 0.
            && extent.height > 0.
            && p.x >= 0.
            && p.y >= 0.
            && p.x + extent.width <= size.width as f32
            && p.y + extent.height <= size.height as f32,
        "editor outside the window: {p:?} {extent:?}"
    );
    assert_eq!(
        editor.accessible_value().as_deref(),
        Some(text),
        "Slint accessible editor value"
    );
    editor
}

async fn accept_edit(
    controller: &mut Controller,
    edits: &mut mpsc::UnboundedReceiver<Command>,
    key: &Destination,
    text: &str,
) -> u64 {
    let command = edits
        .try_recv()
        .expect("editing through Slint must enqueue Edit");
    let Command::Edit(epoch, target, draft) = &command else {
        panic!("editing must enqueue only Edit");
    };
    assert_eq!(*epoch, controller.epoch);
    assert_eq!(target, key);
    assert_eq!(draft.text, text);
    let edit = draft.edit;
    if controller.managed_runtime {
        controller.foreground_command(command).await;
    } else {
        controller.command(command);
    }
    assert_eq!(controller.snapshot().draft.text, text);
    edit
}
