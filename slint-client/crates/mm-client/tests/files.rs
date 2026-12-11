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
    author.download_file(&reply_file.id, &saved).await.unwrap();
    assert_eq!(fs::read(&saved).unwrap(), bytes);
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
    fs::write(&saved, "previous content").unwrap();
    assert_eq!(
        client.download_file("current", &saved).await,
        Err(FileError::Api(Error::Transport))
    );
    assert_eq!(
        client.download_file("elsewhere", &saved).await,
        Err(FileError::Api(Error::Redirect))
    );
    assert_eq!(fs::read(&saved).unwrap(), b"previous content");
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    assert_eq!(
        outside.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    mock.join().unwrap();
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
