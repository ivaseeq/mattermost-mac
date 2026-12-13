#[path = "downloads_test/exit.rs"]
mod exit;
use super::*;
use crate::controller::{
    send_tests::request_with_headers,
    tests::{directory_fixture, history_post},
};
use serde_json::{Value, json};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
    time::{sleep, timeout},
};

const SAVE_AGAIN_NOTICE: &str = "The conversation changed while checking the attachment. Choose Save again from the original message.";

async fn retrieve(listener: &TcpListener, path: &str) -> TcpStream {
    let (mut socket, _) = listener.accept().await.unwrap();
    let (headers, _) = request_with_headers(&mut socket).await;
    assert_eq!(
        headers.lines().next().unwrap(),
        format!("GET {path} HTTP/1.1")
    );
    if path.ends_with("/info") {
        assert!(
            headers
                .to_ascii_lowercase()
                .contains("cache-control: no-cache, no-store")
        );
    }
    socket
}

async fn start_download(listener: &TcpListener, path: &std::path::Path) -> (Controller, TcpStream) {
    let address = format!("http://{}/", listener.local_addr().unwrap());
    let (session, ()) = tokio::join!(Client::resume(&address, "fixture"), async {
        retrieve(listener, "/api/v4/users/me")
            .await
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 36\r\nConnection: close\r\n\r\n{\"id\":\"viewer\",\"username\":\"fixture\"}")
            .await
            .unwrap();
    });
    let mut controller = Controller::default();
    controller.favorite_pending = true;
    controller.install_directory(directory_fixture("alpha", &["private"]));
    controller.client = Some(session.unwrap());
    let mut post = history_post("source", 1, "private");
    post.files.push(FileInfo {
        id: "attachment".into(),
        name: "attachment.txt".into(),
        size: Some(12),
        mime_type: None,
    });
    controller.workspace.posts.push(post);
    submit_download(&mut controller, path);
    let mut socket = retrieve(listener, "/api/v4/files/attachment").await;
    socket
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\nhello ")
        .await
        .unwrap();
    // Observe the prefix through a fresh file handle. Directory listings on
    // NTFS can retain a stale length while the writer has the file open.
    let parent = path.parent().unwrap();
    loop {
        let written = std::fs::read_dir(parent).unwrap().any(|entry| {
            let entry = entry.unwrap();
            entry.path() != path
                && std::fs::read(entry.path()).is_ok_and(|bytes| bytes == b"hello ")
        });
        if written {
            break;
        }
        assert!(
            controller.jobs.try_join_next().is_none(),
            "download finished before the server released the rest of the file"
        );
        sleep(Duration::from_millis(5)).await;
    }
    assert!(!path.exists());
    (controller, socket)
}

fn submit_download(ctrl: &mut Controller, path: &std::path::Path) {
    ctrl.command(Command::Download(
        ctrl.epoch,
        Destination {
            room: "private".into(),
            root: None,
        },
        "attachment".into(),
        path.to_owned(),
    ));
}

async fn complete_download(ctrl: &mut Controller) {
    match ctrl.jobs.join_next().await.expect("download task") {
        Ok(job) => {
            assert!(matches!(&job, Job::Download(..)));
            ctrl.complete(job);
        }
        Err(error) => assert!(error.is_cancelled(), "{error}"),
    }
}

async fn finish_body(mut socket: TcpStream) {
    socket.write_all(b"world!").await.unwrap();
}

async fn metadata(mut socket: TcpStream, status: &str, value: Value) {
    let body = value.to_string();
    socket
        .write_all(
            format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len(),
            )
            .as_bytes(),
        )
        .await
        .unwrap();
}

async fn file_owner(listener: &TcpListener, file: &str, post: &str) {
    metadata(
        retrieve(listener, &format!("/api/v4/files/{file}/info")).await,
        "200 OK",
        json!({"id":file,"post_id":post,"channel_id":"private","delete_at":0}),
    )
    .await;
}

async fn post_location(listener: &TcpListener, post: &str, exists: bool) {
    let socket = retrieve(listener, &format!("/api/v4/posts/{post}/info")).await;
    if exists {
        metadata(
            socket,
            "200 OK",
            json!({"channel_id":"private","team_id":"alpha","has_joined_channel":true}),
        )
        .await;
    } else {
        metadata(socket, "404 Not Found", json!({})).await;
    }
}

async fn verify_download(ctrl: &mut Controller, listener: &TcpListener, file: &str, post: &str) {
    file_owner(listener, file, post).await;
    post_location(listener, post, true).await;
    complete_download(ctrl).await;
}

async fn hold_post_refresh(ctrl: &mut Controller, listener: &TcpListener) -> TcpStream {
    // Apply the room-level event, but hold the resulting timeline response.
    ctrl.directory_dirty = false;
    ctrl.next_directory = Instant::now() + Duration::from_secs(30);
    ctrl.live_event(Some(LiveEvent::PostChanged(Some("private".into()))));
    let (mut socket, _) = listener.accept().await.unwrap();
    let (headers, _) = request_with_headers(&mut socket).await;
    assert!(headers.starts_with("GET /api/v4/channels/private/posts?"));
    socket
}

#[tokio::test]
async fn post_deleted_during_save_cannot_publish_while_a_neighbor_still_can() {
    timeout(Duration::from_secs(5), async {
        let directory = tempfile::tempdir().unwrap();
        let deleted = directory.path().join("deleted.txt");
        let neighbor = directory.path().join("neighbor.txt");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut ctrl, stream) = start_download(&listener, &deleted).await;
        let mut other_post = history_post("neighbor", 2, "private");
        other_post.files.push(FileInfo {
            id: "otherfile".into(),
            name: "neighbor.txt".into(),
            size: Some(12),
            mime_type: None,
        });
        ctrl.workspace.posts.push(other_post);
        ctrl.command(Command::Download(
            ctrl.epoch,
            Destination {
                room: "private".into(),
                root: None,
            },
            "otherfile".into(),
            neighbor.clone(),
        ));
        let mut other = retrieve(&listener, "/api/v4/files/otherfile").await;
        other
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\nhello ")
            .await
            .unwrap();

        // The event names only the room. Keep the old visible post while
        // the exact attachment relationship has changed on the server.
        let _refresh = hold_post_refresh(&mut ctrl, &listener).await;
        assert!(ctrl.workspace.posts.iter().any(|post| post.id == "source"));
        assert!(!ctrl.denied.contains_key("private"));
        finish_body(stream).await;
        complete_download(&mut ctrl).await;
        assert!(
            !deleted.exists(),
            "the old download reached the chooser path"
        );
        // The file row can outlive a deleted post.
        file_owner(&listener, "attachment", "source").await;
        post_location(&listener, "source", false).await;
        complete_download(&mut ctrl).await;
        assert!(!deleted.exists());
        assert!(!ctrl.denied.contains_key("private"));

        finish_body(other).await;
        complete_download(&mut ctrl).await;
        verify_download(&mut ctrl, &listener, "otherfile", "neighbor").await;
        assert_eq!(std::fs::read(&neighbor).unwrap(), b"hello world!");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn stale_positive_download_proof_cannot_publish_after_a_new_post_event() {
    timeout(Duration::from_secs(5), async {
        let directory = tempfile::tempdir().unwrap();
        let selected = directory.path().join("chosen.txt");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut ctrl, stream) = start_download(&listener, &selected).await;
        finish_body(stream).await;
        complete_download(&mut ctrl).await;
        file_owner(&listener, "attachment", "source").await;
        post_location(&listener, "source", true).await;
        let queued = ctrl.jobs.join_next().await.unwrap().unwrap();
        assert!(matches!(&queued, Job::Download(..)));
        let _refresh = hold_post_refresh(&mut ctrl, &listener).await;
        ctrl.complete(queued);
        assert!(!selected.exists());

        // Same file ID and room are insufficient when the file now belongs
        // to a different post. There must be no fallback to that owner.
        file_owner(&listener, "attachment", "other").await;
        complete_download(&mut ctrl).await;
        assert!(!selected.exists());
        assert!(!ctrl.denied.contains_key("private"));
        assert_eq!(ctrl.jobs.len(), 1, "only the held timeline may remain");
        ctrl.stop_jobs_for_exit().await;
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn repeated_neighbor_edits_stop_save_after_one_recheck_and_allow_a_manual_retry() {
    timeout(Duration::from_secs(5), async {
        let directory = tempfile::tempdir().unwrap();
        let selected = directory.path().join("chosen.txt");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut ctrl, stream) = start_download(&listener, &selected).await;
        finish_body(stream).await;
        complete_download(&mut ctrl).await;

        for edit in [3, 4] {
            file_owner(&listener, "attachment", "source").await;
            post_location(&listener, "source", true).await;
            let checked = ctrl.jobs.join_next().await.unwrap().unwrap();
            assert!(matches!(&checked, Job::Download(..)));
            let refresh = hold_post_refresh(&mut ctrl, &listener).await;
            metadata(
                refresh,
                "200 OK",
                json!({
                    "order": ["neighbor", "source"],
                    "posts": {
                        "source": {
                            "id":"source", "channel_id":"private", "user_id":"viewer",
                            "message":"unchanged", "create_at":1, "file_ids":["attachment"]
                        },
                        "neighbor": {
                            "id":"neighbor", "channel_id":"private", "user_id":"viewer",
                            "message":"edited", "create_at":2, "edit_at":edit
                        }
                    }
                }),
            )
            .await;
            let timeline = ctrl.jobs.join_next().await.unwrap().unwrap();
            assert!(matches!(&timeline, Job::View { .. }));
            ctrl.complete(timeline);
            assert!(
                ctrl.workspace
                    .posts
                    .iter()
                    .any(|post| post.id == "neighbor" && post.edited_at == edit)
            );
            ctrl.complete(checked);
            assert!(!selected.exists());
        }

        assert!(ctrl.jobs.is_empty(), "a third proof was started");
        assert_eq!(ctrl.error, SAVE_AGAIN_NOTICE);
        ctrl.stop_jobs_for_exit().await;
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
        assert!(
            timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );

        submit_download(&mut ctrl, &selected);
        assert!(ctrl.error.is_empty());
        retrieve(&listener, "/api/v4/files/attachment")
            .await
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\nhello world!",
            )
            .await
            .unwrap();
        complete_download(&mut ctrl).await;
        verify_download(&mut ctrl, &listener, "attachment", "source").await;
        assert_eq!(std::fs::read(&selected).unwrap(), b"hello world!");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    })
    .await
    .unwrap();
}

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for notice and editor geometry"]
fn download_notice_renders_once_in_the_active_thread() {
    use crate::{AppearanceSettings, PostRow, Postroom};
    use i_slint_backend_testing::{AccessibleRole, ElementHandle};
    use slint::{
        ComponentHandle, ModelRc, PhysicalSize, VecModel,
        platform::{
            Platform, WindowAdapter,
            software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
        },
    };
    use std::rc::Rc;

    struct Screen(Rc<MinimalSoftwareWindow>);
    impl Platform for Screen {
        fn create_window_adapter(
            &self,
        ) -> std::result::Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
            Ok(self.0.clone())
        }
    }

    let screen = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Screen(screen.clone()))).unwrap();
    let ui = Postroom::new().unwrap();
    screen.set_size(PhysicalSize::new(640, 500));
    ui.show().unwrap();
    ui.set_signed_in(true);
    ui.set_selected_team("team".into());
    ui.set_selected_room("private".into());
    ui.set_thread_root("root".into());
    let parent = PostRow {
        id: "root".into(),
        author: "Fixture".into(),
        body: "Thread root".into(),
        ..PostRow::default()
    };
    ui.set_thread_parent(parent.clone());
    ui.set_posts(ModelRc::new(VecModel::from(vec![parent])));
    ui.set_reply_draft("Unsent reply".into());
    let settings = ui.global::<AppearanceSettings>();
    settings.set_ready(true);
    settings.set_message_size("large".into());

    let render = |size: PhysicalSize| {
        for _ in 0..3 {
            slint::platform::update_timers_and_animations();
            let image = ui.window().take_snapshot().unwrap();
            assert_eq!((image.width(), image.height()), (size.width, size.height));
        }
    };
    for (width, height, theme, language, message, visible, reply) in [
        (
            640,
            500,
            "dark",
            "ru",
            SAVE_AGAIN_NOTICE,
            "Пока шла проверка вложения, переписка изменилась. Ещё раз выберите «Сохранить файл» в исходном сообщении.",
            "Ответить",
        ),
        (
            1180,
            790,
            "light",
            "en",
            SAVE_AGAIN_NOTICE,
            SAVE_AGAIN_NOTICE,
            "Send reply",
        ),
        (
            640,
            500,
            "light",
            "ru",
            "Signed in for this session. The sign-in could not be saved.",
            "Вы вошли до закрытия приложения. Сохранить сессию не удалось.",
            "Ответить",
        ),
    ] {
        let size = PhysicalSize::new(width, height);
        screen.set_size(size);
        settings.set_theme(theme.into());
        slint::select_bundled_translation(language).unwrap();
        ui.set_error_text(message.into());
        render(size);
        let mut notices = ElementHandle::find_by_accessible_label(&ui, visible)
            .filter(|item| item.accessible_role() == Some(AccessibleRole::Text));
        let notice = notices.next().expect("visible notice in the active thread");
        assert!(notices.next().is_none(), "duplicate notice at {width}px");
        let send = ElementHandle::find_by_accessible_label(&ui, reply)
            .find(|item| item.accessible_role() == Some(AccessibleRole::Button))
            .expect("reply editor action");
        for item in [notice, send] {
            let p = item.absolute_position();
            let extent = item.size();
            assert!(extent.width > 0. && extent.height > 0.);
            assert!(p.x >= 0. && p.x + extent.width <= width as f32);
            assert!(p.y >= 0. && p.y + extent.height <= height as f32);
        }

        ui.set_error_text("".into());
        render(size);
        assert!(
            ElementHandle::find_by_accessible_label(&ui, visible)
                .next()
                .is_none()
        );
        assert_eq!(ui.get_thread_root(), "root");
        assert_eq!(ui.get_reply_draft(), "Unsent reply");
    }
    ui.hide().unwrap();
}

#[tokio::test]
async fn observed_attachment_removal_retires_the_transfer_even_if_the_post_returns() {
    timeout(Duration::from_secs(5), async {
        let directory = tempfile::tempdir().unwrap();
        let selected = directory.path().join("chosen.txt");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut ctrl, mut stream) = start_download(&listener, &selected).await;
        let selection = ctrl.workspace.selection.clone();
        let original = ctrl.workspace.posts[0].clone();
        let mut detached = original.clone();
        detached.files.clear();
        ctrl.install_view(selection.clone(), Ok((vec![detached], false)), None);
        ctrl.install_view(selection, Ok((vec![original], false)), None);
        let _ = stream.write_all(b"world!").await;
        drop(stream);
        complete_download(&mut ctrl).await;
        assert!(!selected.exists());
        assert!(ctrl.jobs.is_empty());
        ctrl.stop_jobs_for_exit().await;
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn applied_room_revocation_after_partial_response_prevents_save() {
    timeout(Duration::from_secs(5), async {
        let directory = tempfile::tempdir().unwrap();
        let selected = directory.path().join("chosen.txt");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut ctrl, mut stream) = start_download(&listener, &selected).await;
        ctrl.live_event(Some(LiveEvent::MembershipChanged(Some("private".into()))));
        assert!(ctrl.denied.contains_key("private"));
        // A server may finish the body before it notices local cancellation.
        let _ = stream.write_all(b"world!").await;
        drop(stream);
        complete_download(&mut ctrl).await;
        assert!(!selected.exists(), "revoked bytes reached the chooser path");
        ctrl.stop_jobs_for_exit().await;
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn ready_download_cannot_publish_after_access_is_retired() {
    enum Retired {
        RoomThenRegrant,
        RoomMissingFromDirectory,
        Team,
        Reconnect,
        Session,
    }
    for retired in [
        Retired::RoomThenRegrant,
        Retired::RoomMissingFromDirectory,
        Retired::Team,
        Retired::Reconnect,
        Retired::Session,
    ] {
        timeout(Duration::from_secs(5), async {
            let directory = tempfile::tempdir().unwrap();
            let selected = directory.path().join("chosen.txt");
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let (mut ctrl, stream) = start_download(&listener, &selected).await;
            finish_body(stream).await;
            let queued = ctrl.jobs.join_next().await.unwrap().unwrap();
            assert!(matches!(&queued, Job::Download(..)));
            assert!(!selected.exists(), "the worker must only prepare the file");
            assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);

            match retired {
                Retired::RoomThenRegrant => {
                    ctrl.live_event(Some(LiveEvent::MembershipChanged(Some("private".into()))));
                    ctrl.allow_room("private");
                }
                Retired::RoomMissingFromDirectory => {
                    ctrl.install_directory(directory_fixture("alpha", &[]));
                }
                Retired::Team => {
                    ctrl.retire_missing_teams(Vec::new(), String::new());
                }
                Retired::Reconnect => {
                    ctrl.workspace.select_room(None);
                    ctrl.live_event(Some(LiveEvent::Connected));
                }
                Retired::Session => {
                    ctrl.begin_auth("fixture");
                }
            }
            ctrl.complete(queued);
            assert!(!selected.exists());
            ctrl.stop_jobs_for_exit().await;
            assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn download_survives_navigation_and_an_unrelated_room_revocation() {
    timeout(Duration::from_secs(5), async {
        let directory = tempfile::tempdir().unwrap();
        let selected = directory.path().join("chosen.txt");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut ctrl, stream) = start_download(&listener, &selected).await;
        ctrl.install_directory(directory_fixture(
            "alpha",
            &["private", "other", "neighbor"],
        ));
        ctrl.live_event(Some(LiveEvent::MembershipChanged(Some("other".into()))));
        assert!(ctrl.denied.contains_key("other"));
        ctrl.workspace.select_room(Some("neighbor".into()));
        ctrl.intent += 1;
        ctrl.navigation.store(ctrl.intent, Ordering::Release);
        // A source row from the wrong channel in the new viewport is discarded.
        ctrl.install_view(
            ctrl.workspace.selection.clone(),
            Ok((vec![history_post("source", 1, "private")], false)),
            None,
        );
        finish_body(stream).await;
        complete_download(&mut ctrl).await;
        verify_download(&mut ctrl, &listener, "attachment", "source").await;
        assert_eq!(std::fs::read(&selected).unwrap(), b"hello world!");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn publish_preserves_a_file_created_after_download_preparation() {
    timeout(Duration::from_secs(5), async {
        let directory = tempfile::tempdir().unwrap();
        let selected = directory.path().join("chosen.txt");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut ctrl, stream) = start_download(&listener, &selected).await;
        finish_body(stream).await;
        let queued = ctrl.jobs.join_next().await.unwrap().unwrap();
        std::fs::write(&selected, b"another file").unwrap();
        ctrl.complete(queued);
        verify_download(&mut ctrl, &listener, "attachment", "source").await;
        assert_eq!(std::fs::read(&selected).unwrap(), b"another file");
        assert_eq!(ctrl.error, FileError::DestinationExists.to_string());
        ctrl.stop_jobs_for_exit().await;
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    })
    .await
    .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn publish_refuses_a_retargeted_destination_parent() {
    timeout(Duration::from_secs(5), async {
        let directory = tempfile::tempdir().unwrap();
        let original = directory.path().join("original");
        let other = directory.path().join("other");
        let alias = directory.path().join("chooser");
        std::fs::create_dir(&original).unwrap();
        std::fs::create_dir(&other).unwrap();
        std::os::unix::fs::symlink(&original, &alias).unwrap();
        let selected = alias.join("chosen.txt");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut ctrl, stream) = start_download(&listener, &selected).await;
        finish_body(stream).await;
        let queued = ctrl.jobs.join_next().await.unwrap().unwrap();
        std::fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&other, &alias).unwrap();
        ctrl.complete(queued);
        verify_download(&mut ctrl, &listener, "attachment", "source").await;
        assert_eq!(ctrl.error, FileError::Save.to_string());
        ctrl.stop_jobs_for_exit().await;
        assert_eq!(std::fs::read_dir(original).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(other).unwrap().count(), 0);
    })
    .await
    .unwrap();
}
