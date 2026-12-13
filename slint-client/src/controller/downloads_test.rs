use super::*;
use crate::controller::{
    send_tests::request_with_headers,
    tests::{directory_fixture, history_post},
};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
    time::{sleep, timeout},
};

async fn retrieve(listener: &TcpListener, path: &str) -> TcpStream {
    let (mut socket, _) = listener.accept().await.unwrap();
    let (headers, _) = request_with_headers(&mut socket).await;
    assert_eq!(
        headers.lines().next().unwrap(),
        format!("GET {path} HTTP/1.1")
    );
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
    controller.command(Command::Download(
        controller.epoch,
        Destination {
            room: "private".into(),
            root: None,
        },
        "attachment".into(),
        path.to_owned(),
    ));
    let mut socket = retrieve(listener, "/api/v4/files/attachment").await;
    socket
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\nhello ")
        .await
        .unwrap();
    // Observe a disk write so the revoke happens after response acceptance.
    let parent = path.parent().unwrap();
    loop {
        let written = std::fs::read_dir(parent).unwrap().any(|entry| {
            let entry = entry.unwrap();
            entry.path() != path && entry.metadata().unwrap().len() == 6
        });
        if written {
            break;
        }
        sleep(Duration::from_millis(5)).await;
    }
    assert!(!path.exists());
    (controller, socket)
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
        finish_body(stream).await;
        complete_download(&mut ctrl).await;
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
        assert_eq!(std::fs::read(&selected).unwrap(), b"another file");
        assert_eq!(ctrl.error, FileError::DestinationExists.to_string());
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
        assert_eq!(ctrl.error, FileError::Save.to_string());
        assert_eq!(std::fs::read_dir(original).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(other).unwrap().count(), 0);
    })
    .await
    .unwrap();
}
