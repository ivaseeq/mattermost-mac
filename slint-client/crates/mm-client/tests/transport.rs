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

#[tokio::test]
async fn composer_lookups_keep_scope_and_use_safe_server_names() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let site = format!("http://{}/installation", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        for (expected, payload) in [
            ("/users/me", r#"{"id":"me","username":"tester"}"#),
            (
                "/users/autocomplete?name=ma+ri&limit=6&in_team=team&in_channel=room",
                r#"{"users":[{"username":"maria","first_name":"Maria"}],"in_channel":null,
                     "out_of_channel":[{"username":"maria"},{"username":"marius"},{"username":"gone","delete_at":1}]}"#,
            ),
            (
                "/teams/team/channels/autocomplete?name=gen",
                r#"[{"id":"1","name":"general","display_name":"General","type":"O","team_id":"team"},
                     {"id":"2","name":"archived","display_name":"Archived","type":"O","team_id":"team","delete_at":1},
                     {"id":"3","name":"other-team","display_name":"Other team","type":"O","team_id":"elsewhere"}]"#,
            ),
            (
                "/emoji/autocomplete?name=ship",
                r#"[{"name":"ship-it"},{"name":"ship it"}]"#,
            ),
        ] {
            let (mut stream, _) = listener.accept().await.unwrap();
            let headers = request(&mut stream).await;
            assert!(
                headers.starts_with(&format!("GET /installation/api/v4{expected} HTTP/1.1\r\n"))
            );
            assert!(
                headers
                    .to_lowercase()
                    .contains("authorization: bearer fixture-token\r\n")
            );
            respond(&mut stream, "200 OK", "", payload).await;
        }
    });

    let client = Client::resume(&site, "fixture-token").await.unwrap();
    let users = client
        .complete_users("team", "room", "ma ri")
        .await
        .unwrap();
    assert_eq!(
        users
            .iter()
            .map(|user| user.name.as_str())
            .collect::<Vec<_>>(),
        ["maria", "marius"]
    );
    assert_eq!(users[0].detail, "Maria");
    let channels = client.complete_channels("team", "gen").await.unwrap();
    assert_eq!(channels.len(), 1);
    assert_eq!(channels[0].name, "general");
    assert_eq!(
        client.complete_custom_emoji("ship").await.unwrap(),
        ["ship-it"]
    );
    server.await.unwrap();
}

#[tokio::test]
async fn favorites_update_only_one_preference_and_return_the_confirmed_category_order() {
    use serde_json::json;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let site = format!("http://{}/installation", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let categories = |ids| {
            json!({
                "order": ["fav", "custom"],
                "categories": [
                    {"id":"fav","user_id":"me","team_id":"team","type":"favorites","channel_ids":ids},
                    {"id":"custom","user_id":"me","team_id":"team","type":"custom","channel_ids":["room","hidden"]},
                ]
            })
        };
        let view = "/users/me/teams/team/channels/categories";
        for (verb, path, reply) in [
            ("GET", "/users/me", json!({"id":"me","username":"tester"})),
            (
                "GET",
                "/channels/room",
                json!({
                    "id":"room","team_id":"team","name":"room","display_name":"Room","type":"P"
                }),
            ),
            ("GET", view, categories(vec!["existing"])),
            (
                "GET",
                "/channels/room/members/me",
                json!({"channel_id":"room","user_id":"me"}),
            ),
            ("PUT", "/users/me/preferences", json!({"status":"OK"})),
            (
                "GET",
                view,
                categories(vec!["second-session", "room", "existing", "room"]),
            ),
        ] {
            let (mut stream, _) = listener.accept().await.unwrap();
            let message = request(&mut stream).await;
            assert!(message.starts_with(&format!("{verb} /installation/api/v4{path} ")));
            assert!(
                message
                    .to_ascii_lowercase()
                    .contains("authorization: bearer fixture-token\r\n")
            );
            if verb == "PUT" {
                let (_, body) = message.split_once("\r\n\r\n").unwrap();
                assert_eq!(
                    serde_json::from_str::<serde_json::Value>(body).unwrap(),
                    json!([
                        {"user_id":"me","category":"favorite_channel","name":"room","value":"true"}
                    ])
                );
            }
            respond(&mut stream, "200 OK", "", &reply.to_string()).await;
        }
    });

    let client = Client::resume(&site, "fixture-token").await.unwrap();
    assert_eq!(
        client
            .set_channel_favorite("team", "room", true)
            .await
            .unwrap(),
        ["second-session", "room", "existing"]
    );
    server.await.unwrap();
}
