use mm_client::{Client, Error, FileError, MAX_POST_FILES};
use std::{env, fs, time::SystemTime};
use tempfile::tempdir;
use url::Url;

fn variable(name: &str) -> String {
    env::var(name).unwrap_or_else(|_| panic!("Configure fixture variable {name}"))
}

#[tokio::test]
#[ignore = "requires a disposable two-account Mattermost fixture"]
async fn attachments_round_trip_in_channel_and_thread() {
    let address = variable("MM_TEST_URL");
    let url = Url::parse(&address).unwrap();
    assert!(matches!(
        url.host_str(),
        Some("127.0.0.1" | "localhost" | "[::1]")
    ));
    let channel = variable("MM_TEST_CHANNEL");
    let author = Client::resume(&address, &variable("MM_TEST_TOKEN_A"))
        .await
        .unwrap();
    let reader = Client::resume(&address, &variable("MM_TEST_TOKEN_B"))
        .await
        .unwrap();
    assert_ne!(author.me().id, reader.me().id);

    let directory = tempdir().unwrap();
    let source = directory.path().join("Notes & résumé.txt");
    let bytes = "Synthetic file\nWith UTF-8: résumé\n".as_bytes();
    fs::write(&source, bytes).unwrap();
    let upload = author.upload_file(&channel, &source).await.unwrap();
    assert_eq!(upload.size, Some(bytes.len() as u64));
    assert!(matches!(
        author.upload_file(&channel, directory.path()).await,
        Err(FileError::Read)
    ));

    let timestamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let marker = format!("postroom-media-{timestamp}");
    let too_many = vec![upload.id.clone(); MAX_POST_FILES + 1];
    assert!(matches!(
        author
            .send_with_files(&channel, None, "", &marker, &too_many)
            .await,
        Err(Error::InvalidInput(_))
    ));
    let root = author
        .send_with_files(
            &channel,
            None,
            "",
            &marker,
            std::slice::from_ref(&upload.id),
        )
        .await
        .unwrap();
    assert_eq!(root.files[0].id, upload.id);
    assert_eq!(
        author
            .recover_send(&channel, &marker)
            .await
            .unwrap()
            .unwrap()
            .id,
        root.id
    );
    let posts = reader.posts(&channel).await.unwrap();
    let peer_root = posts.iter().find(|post| post.id == root.id).unwrap();
    assert_eq!(peer_root.files[0].id, upload.id);
    assert_eq!(
        peer_root.files[0].name,
        source.file_name().unwrap().to_str().unwrap()
    );
    assert_eq!(
        reader.file_info(&upload.id).await.unwrap().name,
        peer_root.files[0].name
    );

    let saved = directory.path().join("from-channel.txt");
    let team = variable("MM_TEST_TEAM");
    reader
        .require_download_source(&channel, Some(&team), &root.id, &upload.id)
        .await
        .unwrap();
    reader.download_file(&upload.id, &saved).await.unwrap();
    assert_eq!(fs::read(&saved).unwrap(), bytes);

    let reply_file = reader.upload_file(&channel, &source).await.unwrap();
    let reply_marker = format!("{marker}-reply");
    let reply = reader
        .send_with_files(
            &channel,
            Some(&root.id),
            "Thread attachment",
            &reply_marker,
            std::slice::from_ref(&reply_file.id),
        )
        .await
        .unwrap();
    let thread = author.thread(&root.id).await.unwrap();
    let peer_reply = thread.iter().find(|post| post.id == reply.id).unwrap();
    assert_eq!(peer_reply.files[0].id, reply_file.id);
    fs::write(&saved, "previous content").unwrap();
    assert!(author.download_file("not-a-file", &saved).await.is_err());
    assert_eq!(fs::read(&saved).unwrap(), b"previous content");
    assert_eq!(
        author.download_file(&reply_file.id, &saved).await,
        Err(FileError::DestinationExists)
    );
    assert_eq!(fs::read(&saved).unwrap(), b"previous content");
    let fresh = directory.path().join("from-thread.txt");
    author
        .require_download_source(&channel, Some(&team), &reply.id, &reply_file.id)
        .await
        .unwrap();
    assert!(
        author
            .require_download_source(&channel, Some(&team), &root.id, &reply_file.id)
            .await
            .is_err()
    );
    author.download_file(&reply_file.id, &fresh).await.unwrap();
    assert_eq!(fs::read(&fresh).unwrap(), bytes);
}

#[tokio::test]
async fn interrupted_and_redirected_downloads_preserve_the_destination() {
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        time::Duration,
    };

    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = server.local_addr().unwrap();
    let outside = TcpListener::bind("127.0.0.1:0").unwrap();
    let destination_port = outside.local_addr().unwrap().port();
    outside.set_nonblocking(true).unwrap();

    let mock = std::thread::spawn(move || {
        let respond = |expected_path: &str, response: &str| {
            let (mut stream, _) = server.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut headers = BufReader::new(&stream).lines().map(Result::unwrap);
            assert_eq!(
                headers.next().unwrap(),
                format!("GET {expected_path} HTTP/1.1")
            );
            assert!(
                headers
                    .take_while(|line| !line.is_empty())
                    .any(|line| line.eq_ignore_ascii_case("Authorization: Bearer fixture-token"))
            );
            stream.write_all(response.as_bytes()).unwrap();
        };
        let profile = r#"{"id":"author","username":"fixture"}"#;
        respond(
            "/api/v4/users/me",
            &format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{profile}",
                profile.len()
            ),
        );
        respond(
            "/api/v4/files/current",
            "HTTP/1.1 200 OK\r\nContent-Length: 1000\r\nConnection: close\r\n\r\ntruncated",
        );
        respond(
            "/api/v4/files/elsewhere",
            &format!(
                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{destination_port}/file\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ),
        );
    });

    let client = Client::resume(&format!("http://{origin}"), "fixture-token")
        .await
        .unwrap();
    let directory = tempdir().unwrap();
    let saved = directory.path().join("attachment.txt");
    assert_eq!(
        client.download_file("current", &saved).await,
        Err(FileError::Api(Error::Transport))
    );
    assert_eq!(
        client.download_file("elsewhere", &saved).await,
        Err(FileError::Api(Error::Redirect))
    );
    assert!(!saved.exists());
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
    assert_eq!(
        outside.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    mock.join().unwrap();
}

async fn accept_download(
    listener: &tokio::net::TcpListener,
    expected: &str,
) -> tokio::net::TcpStream {
    use tokio::io::AsyncReadExt;

    let (mut stream, _) = listener.accept().await.unwrap();
    let mut request = Vec::new();
    while !request.ends_with(b"\r\n\r\n") {
        assert!(request.len() < 4096);
        request.push(stream.read_u8().await.unwrap());
    }
    let request = String::from_utf8(request).unwrap();
    assert!(request.starts_with(&format!("GET {expected} ")));
    assert!(
        request
            .to_ascii_lowercase()
            .contains("authorization: bearer fixture-token\r\n")
    );
    stream
}

async fn sign_in_download_fixture(listener: &tokio::net::TcpListener) {
    use tokio::io::AsyncWriteExt;

    let profile = r#"{"id":"author","username":"fixture"}"#;
    let mut stream = accept_download(listener, "/api/v4/users/me").await;
    stream
        .write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{profile}",
                profile.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn save_does_not_replace_a_file_created_after_choosing_the_path() {
    use tokio::{
        io::AsyncWriteExt,
        net::TcpListener,
        time::{Duration, timeout},
    };

    timeout(Duration::from_secs(5), async {
        let directory = tempdir().unwrap();
        let selected = directory.path().join("selected.txt");
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", server.local_addr().unwrap());
        let fixture = tokio::spawn(async move {
            sign_in_download_fixture(&server).await;
            if let Ok(mut stream) = timeout(
                Duration::from_millis(300), accept_download(&server, "/api/v4/files/attachment")
            ).await {
                stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\nreplacement").await.unwrap();
                return false;
            }
            true
        });
        let client = Client::resume(&url, "fixture-token").await.unwrap();
        // The file did not exist when the chooser selected the path.
        assert!(!selected.exists());
        fs::write(&selected, b"concurrent writer").unwrap();
        let result = client.download_file("attachment", &selected).await;
        assert_eq!(fs::read(&selected).unwrap(), b"concurrent writer");
        assert_eq!(result, Err(FileError::DestinationExists));
        assert!(fixture.await.unwrap(), "known collisions must not fetch the attachment");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }).await.unwrap();
}

#[tokio::test]
async fn save_keeps_a_concurrent_file_during_streaming_and_publishes_a_fresh_path() {
    use tokio::{
        io::AsyncWriteExt,
        net::TcpListener,
        sync::oneshot,
        time::{Duration, timeout},
    };

    timeout(Duration::from_secs(5), async {
        let directory = tempdir().unwrap();
        let selected = directory.path().join("raced.txt");
        let alternate = directory.path().join("separate.txt");
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", server.local_addr().unwrap());
        let (headers_sent, headers_ready) = oneshot::channel();
        let (created, path_available) = oneshot::channel();
        let fixture = tokio::spawn(async move {
            sign_in_download_fixture(&server).await;
            let mut stream = accept_download(&server, "/api/v4/files/attachment").await;
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\nhello ").await.unwrap();
            headers_sent.send(()).unwrap();
            path_available.await.unwrap();
            stream.write_all(b"world!").await.unwrap();
            drop(stream);

            let mut stream = accept_download(&server, "/api/v4/files/attachment").await;
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\nhello world!").await.unwrap();
        });
        let client = Client::resume(&url, "fixture-token").await.unwrap();
        let (result, ()) = tokio::join!(
            client.download_file("attachment", &selected),
            async {
                headers_ready.await.unwrap();
                assert!(!selected.exists(), "must not publish partial data");
                fs::write(&selected, b"other bytes").unwrap();
                created.send(()).unwrap();
            }
        );
        assert_eq!(result, Err(FileError::DestinationExists));
        assert_eq!(fs::read(&selected).unwrap(), b"other bytes");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
        client.download_file("attachment", &alternate).await.unwrap();
        assert_eq!(fs::read(&alternate).unwrap(), b"hello world!");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
        fixture.await.unwrap();
    }).await.unwrap();
}

#[tokio::test]
#[ignore = "requires an explicitly disposable two-account Mattermost fixture"]
async fn thumbnail_is_available_to_joined_peer_through_authenticated_derivative() {
    let address = variable("MM_TEST_URL");
    assert!(matches!(
        Url::parse(&address).unwrap().host_str(),
        Some("127.0.0.1" | "localhost" | "[::1]")
    ));
    let channel = variable("MM_TEST_CHANNEL");
    let author = Client::resume(&address, &variable("MM_TEST_TOKEN_A"))
        .await
        .unwrap();
    let reader = Client::resume(&address, &variable("MM_TEST_TOKEN_B"))
        .await
        .unwrap();
    assert_ne!(author.me().id, reader.me().id);
    let room = tempdir().unwrap();
    let original = room.path().join("synthetic-preview.png");
    image::RgbImage::from_pixel(480, 240, image::Rgb([75, 125, 160]))
        .save(&original)
        .unwrap();
    let timestamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let upload = author.upload_file(&channel, &original).await.unwrap();
    let draft_ids = [upload.id.clone()];
    let pending = author
        .verify_draft_files(&channel, None, &draft_ids)
        .await
        .unwrap();
    assert_eq!(pending[0].as_ref().unwrap().id, upload.id);
    let pending_image = author.image_thumbnail(&upload.id).await.unwrap();
    let preview = image::load_from_memory(&pending_image).unwrap();
    assert!(preview.width() < 480 && preview.height() < 240);
    let post = author
        .send_with_files(
            &channel,
            None,
            "Synthetic preview",
            &format!("thumbnail-{timestamp}"),
            &[upload.id.clone()],
        )
        .await
        .unwrap();
    let posts = reader.posts(&channel).await.unwrap();
    let attachment = &posts.iter().find(|row| row.id == post.id).unwrap().files[0];
    assert_eq!(attachment.id, upload.id);
    assert_eq!(attachment.mime_type.as_deref(), Some("image/png"));
    assert!(
        author
            .verify_draft_files(&channel, None, &draft_ids)
            .await
            .unwrap()[0]
            .is_none()
    );
    let thumbnail = reader.image_thumbnail(&attachment.id).await.unwrap();
    let image = image::load_from_memory(&thumbnail).unwrap();
    assert!(image.width() < 480 && image.height() < 240);
    let saved = room.path().join("saved.png");
    reader.download_file(&attachment.id, &saved).await.unwrap();
    assert_eq!(fs::read(saved).unwrap(), fs::read(original).unwrap());
}

#[tokio::test]
async fn thumbnail_rejects_declared_and_streamed_oversize_and_redirected_origin() {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        time::{Duration, timeout},
    };
    timeout(Duration::from_secs(5), async {
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let outside = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let canonical = format!("http://{}", server.local_addr().unwrap());
        let fixture = tokio::spawn(async move {
            let names = ["users/me", "files/large/thumbnail", "files/chunked/thumbnail", "files/otherSite/thumbnail"];
            for name in names {
                let (mut stream, _) = server.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    assert!(request.len() < 4096);
                    request.push(stream.read_u8().await.unwrap());
                }
                let request = String::from_utf8(request).unwrap();
                assert!(request.starts_with(&format!("GET /api/v4/{name} ")));
                assert!(request.to_ascii_lowercase().contains("authorization: bearer fixture-token\r\n"));
                let response = match name {
                    "users/me" => {
                        let body = r#"{"id":"fixture-actor","username":"fixture"}"#;
                        format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len())
                    }
                    "files/large/thumbnail" => "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2097153\r\n\r\n".into(),
                    "files/chunked/thumbnail" => "HTTP/1.1 200 OK\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n200001\r\n".into(),
                    _ => format!("HTTP/1.1 302 Found\r\nConnection: close\r\nLocation: http://{}/bad\r\nContent-Length: 0\r\n\r\n", outside.local_addr().unwrap()),
                };
                stream.write_all(response.as_bytes()).await.unwrap();
                if name == "files/chunked/thumbnail" {
                    stream.write_all(&vec![0; 2 * 1024 * 1024 + 1]).await.unwrap();
                    let _ = stream.write_all(b"\r\n0\r\n\r\n").await;
                }
            }
            assert!(timeout(Duration::from_millis(100), outside.accept()).await.is_err());
        });
        let client = Client::resume(&canonical, "fixture-token").await.unwrap();
        assert_eq!(client.image_thumbnail("large").await, Err(Error::InvalidResponse));
        assert_eq!(client.image_thumbnail("chunked").await, Err(Error::InvalidResponse));
        assert_eq!(client.image_thumbnail("otherSite").await, Err(Error::Redirect));
        fixture.await.unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn draft_file_verification_rejects_invalid_metadata_access_and_reply_target() {
    use serde_json::json;
    use tokio::{
        io::AsyncWriteExt,
        net::TcpListener,
        time::{Duration, timeout},
    };

    let member = json!({"channel_id": "room", "user_id": "author"});
    let upload = json!({
        "id":"draftfile", "name":"fixture.txt", "channel_id":"room", "user_id":"author",
        "delete_at":0
    });
    let room_member = "/api/v4/channels/room/members/author";
    let file_info = "/api/v4/files/draftfile/info";
    let reply = "/api/v4/posts/thread-root";
    let success = |body: &serde_json::Value| ("200 OK", body.clone());
    let denial = ("403 Forbidden", json!({}));
    let missing = ("404 Not Found", json!({}));
    let retry = ("503 Service Unavailable", json!({}));
    let with_field = |key: &str, value| {
        let mut data = upload.clone();
        data[key] = value;
        success(&data)
    };
    let mut cases = Vec::new();
    for invalid_file in [
        with_field("user_id", json!("wrong-account")),
        with_field("channel_id", json!("wrong-channel")),
        with_field("id", json!("wrong-id")),
        with_field("delete_at", json!(42)),
        with_field("post_id", json!("already-attached")),
        denial.clone(),
        missing,
    ] {
        cases.push((
            None,
            vec![
                (room_member, success(&member)),
                (file_info, invalid_file),
                (room_member, success(&member)),
            ],
            Ok(vec![None]),
        ));
    }
    cases.extend([
        (
            None,
            vec![(room_member, denial.clone())],
            Err(Error::Http(reqwest::StatusCode::FORBIDDEN)),
        ),
        (
            None,
            vec![
                (room_member, success(&member)),
                (file_info, success(&upload)),
                (room_member, denial),
            ],
            Err(Error::Http(reqwest::StatusCode::FORBIDDEN)),
        ),
        (
            None,
            vec![(room_member, success(&member)), (file_info, retry)],
            Err(Error::Http(reqwest::StatusCode::SERVICE_UNAVAILABLE)),
        ),
        (
            Some("thread-root"),
            vec![
                (room_member, success(&member)),
                (file_info, success(&upload)),
                (
                    reply,
                    success(&json!({
                        "id":"thread-root", "channel_id":"wrong-channel", "delete_at":0
                    })),
                ),
            ],
            Err(Error::InvalidResponse),
        ),
    ]);

    for (root, responses, expected) in cases {
        timeout(Duration::from_secs(5), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = format!("http://{}", listener.local_addr().unwrap());
            let fixture = tokio::spawn(async move {
                sign_in_download_fixture(&listener).await;
                for (path, (status, body)) in responses {
                    let mut stream = accept_download(&listener, path).await;
                    let body = body.to_string();
                    stream.write_all(format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: application/json\r\n\r\n{body}",
                        body.len()
                    ).as_bytes()).await.unwrap();
                }
            });
            let client = Client::resume(&address, "fixture-token").await.unwrap();
            assert_eq!(
                client.verify_draft_files("room", root, &["draftfile".into()]).await,
                expected
            );
            fixture.await.unwrap();
        }).await.unwrap();
    }
}
