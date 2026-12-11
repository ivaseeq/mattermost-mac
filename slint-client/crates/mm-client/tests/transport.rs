use mm_client::{Client, Error};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

async fn request(stream: &mut TcpStream) -> String {
    let mut buffer = Vec::new();
    loop {
        let mut chunk = [0_u8; 4096];
        let count = stream.read(&mut chunk).await.unwrap();
        assert!(count != 0);
        buffer.extend_from_slice(&chunk[..count]);
        let Some(headers_end) = buffer.windows(4).position(|section| section == b"\r\n\r\n") else {
            continue;
        };
        let headers = std::str::from_utf8(&buffer[..headers_end]).unwrap();
        let length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().unwrap())
            })
            .unwrap_or(0);
        if buffer.len() >= headers_end + 4 + length {
            return String::from_utf8(buffer).unwrap();
        }
    }
}

async fn respond(stream: &mut TcpStream, code: &str, headers: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {code}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{headers}\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await.unwrap();
}

#[tokio::test]
async fn credentials_stay_on_the_selected_installation_even_after_a_redirect() {
    let original = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let other = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let site = format!("http://{}/installation", original.local_addr().unwrap());
    let redirect = format!(
        "Location: http://{}/receiver\r\n",
        other.local_addr().unwrap()
    );
    let handler = tokio::spawn(async move {
        let (mut stream, _) = original.accept().await.unwrap();
        let request = request(&mut stream).await;
        assert!(request.starts_with("GET /installation/api/v4/users/me HTTP/1.1\r\n"));
        assert!(
            request
                .to_ascii_lowercase()
                .contains("authorization: bearer test-access-token\r\n")
        );
        respond(&mut stream, "307 Temporary Redirect", &redirect, "").await;
    });
    let error = Client::resume(&site, "test-access-token")
        .await
        .err()
        .unwrap();
    assert_eq!(error, Error::Redirect);
    handler.await.unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), other.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn mfa_uses_the_json_token_field_and_keeps_server_errors_private() {
    let original = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let site = format!("http://{}/installation", original.local_addr().unwrap());
    let handler = tokio::spawn(async move {
        let (mut stream, _) = original.accept().await.unwrap();
        let request = request(&mut stream).await;
        assert!(request.starts_with("POST /installation/api/v4/users/login HTTP/1.1\r\n"));
        let (_, body) = request.split_once("\r\n\r\n").unwrap();
        let body: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["login_id"], "fixture-user");
        assert_eq!(body["password"], "test-password");
        assert_eq!(body["token"], "123456");
        respond(
            &mut stream,
            "403 Forbidden",
            "",
            r#"{"message":"test-password with 123456"}"#,
        )
        .await;
    });
    let error = Client::login_with_mfa(&site, "fixture-user", "test-password", "123456")
        .await
        .err()
        .unwrap();
    assert_eq!(error, Error::Http(reqwest::StatusCode::FORBIDDEN));
    assert_eq!(error.status(), Some(403));
    assert!(!format!("{error} {error:?}").contains("test-password"));
    assert!(!format!("{error} {error:?}").contains("123456"));
    handler.await.unwrap();
}

#[tokio::test]
async fn viewing_a_collapsed_channel_does_not_mark_followed_threads_read() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let site = format!("http://{}/installation", listener.local_addr().unwrap());
    let handler = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        assert!(
            request(&mut stream)
                .await
                .starts_with("GET /installation/api/v4/users/me ")
        );
        respond(
            &mut stream,
            "200 OK",
            "",
            r#"{"id":"fixture-user","username":"fixture"}"#,
        )
        .await;
        drop(stream);

        let (mut stream, _) = listener.accept().await.unwrap();
        let view = request(&mut stream).await;
        assert!(view.starts_with("POST /installation/api/v4/channels/members/me/view "));
        let (_, body) = view.split_once("\r\n\r\n").unwrap();
        let body: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["channel_id"], "fixture-channel");
        assert_eq!(body["collapsed_threads_supported"], true);
        respond(&mut stream, "200 OK", "", r#"{}"#).await;
    });
    let client = Client::resume(&site, "test-access-token").await.unwrap();
    client.mark_read("fixture-channel").await.unwrap();
    handler.await.unwrap();
}
