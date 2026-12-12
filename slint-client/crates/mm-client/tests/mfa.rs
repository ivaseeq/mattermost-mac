use mm_client::{Client, Error};
use reqwest::StatusCode;
use serde_json::{Value, json};
use std::env;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

const VERIFICATION_REQUIRED: &str = "mfa.validate_token.authenticate.app_error";
const BAD_CODE: &str = "api.user.check_user_mfa.bad_code.app_error";
const PROBE: &str = "401 Unauthorized";
const PASSWORD: &str = "fixture-password";

#[tokio::test]
#[ignore = "requires a disposable server with synthetic user A enrolled in TOTP"]
async fn enrolled_totp_accepts_only_a_current_code() {
    fn fixture_var(name: &str) -> String {
        env::var(name).unwrap_or_else(|_| panic!("Configure fixture variable {name}"))
    }

    let base = fixture_var("MM_TEST_URL");
    let origin = url::Url::parse(&base).expect("fixture URL");
    assert_eq!(origin.scheme(), "http");
    assert_eq!(origin.host_str(), Some("127.0.0.1"));
    assert!(origin.path() == "/" && origin.username().is_empty() && origin.password().is_none());
    let login = fixture_var("MM_TEST_USER_A");
    let password = fixture_var("MM_TEST_PASSWORD_A");

    assert!(matches!(
        Client::login(&base, &login, &password).await,
        Err(Error::MfaRequired(_))
    ));
    let invalid = fixture_var("MM_TEST_TOTP_INVALID_CODE");
    assert!(matches!(
        Client::login_with_mfa(&base, &login, &password, &invalid).await,
        Err(Error::MfaCodeRejected(_))
    ));
    let current = fixture_var("MM_TEST_TOTP_CURRENT_CODE");
    let session = Client::login_with_mfa(&base, &login, &password, &current)
        .await
        .expect("Mattermost did not accept the fresh code");
    let confirmed = Client::resume(&base, session.token()).await.unwrap();
    assert_eq!(confirmed.me().id, fixture_var("MM_TEST_USER_ID_A"));
}

async fn fixture() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/installation", listener.local_addr().unwrap());
    (listener, url)
}

async fn exchange(
    listener: &TcpListener,
    code: Option<&str>,
    status: &str,
    headers: &str,
    response_body: Value,
) {
    let (socket, _) = listener.accept().await.unwrap();
    let mut reader = BufReader::new(socket);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    assert_eq!(line, "POST /installation/api/v4/users/login HTTP/1.1\r\n");

    let mut length = 0;
    loop {
        line.clear();
        assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some((field, value)) = line.split_once(':') {
            assert!(!field.eq_ignore_ascii_case("authorization"));
            if field.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap();
            }
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await.unwrap();
    let mut expected = json!({"login_id": "fixture-user", "password": PASSWORD});
    if let Some(code) = code {
        expected["token"] = json!(code);
    }
    assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), expected);

    let body = response_body.to_string();
    let response = format!(
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{headers}\r\n{body}",
        body.len()
    );
    reader
        .into_inner()
        .write_all(response.as_bytes())
        .await
        .unwrap();
}

#[tokio::test]
async fn challenge_then_wrong_and_expired_codes_can_be_retried_explicitly() {
    let (listener, url) = fixture().await;
    let server = tokio::spawn(async move {
        exchange(
            &listener,
            None,
            PROBE,
            "",
            json!({"id": VERIFICATION_REQUIRED, "message": PASSWORD}),
        )
        .await;
        for value in ["111111", "222222"] {
            exchange(
                &listener,
                Some(value),
                PROBE,
                "",
                json!({"id": BAD_CODE, "message": format!("raw {value} {PASSWORD}")}),
            )
            .await;
        }
        exchange(
            &listener,
            Some("012345"),
            "200 OK",
            "Token: fixture-session\r\n",
            json!({"id": "fixture-user-id", "username": "fixture-user"}),
        )
        .await;
    });

    let challenge = Client::login(&url, "fixture-user", PASSWORD)
        .await
        .err()
        .unwrap();
    assert_eq!(challenge, Error::MfaRequired(StatusCode::UNAUTHORIZED));
    assert_eq!(challenge.status(), Some(401));
    assert!(!format!("{challenge} {challenge:?}").contains(PASSWORD));

    for value in ["111111", "222222"] {
        let rejected = Client::login_with_mfa(&url, "fixture-user", PASSWORD, value)
            .await
            .err()
            .unwrap();
        assert_eq!(rejected, Error::MfaCodeRejected(StatusCode::UNAUTHORIZED));
        assert_eq!(rejected.status(), Some(401));
        let message = format!("{rejected} {rejected:?}");
        assert!(!message.contains(PASSWORD));
        assert!(!message.contains(value));
    }

    let client = Client::login_with_mfa(&url, "fixture-user", PASSWORD, " 012345 ")
        .await
        .unwrap();
    assert_eq!(client.me().id, "fixture-user-id");
    assert_eq!(client.token(), "fixture-session");
    server.await.unwrap();
}

#[tokio::test]
async fn unverified_or_oversized_error_bodies_do_not_create_challenges() {
    let (listener, url) = fixture().await;
    let server = tokio::spawn(async move {
        exchange(
            &listener,
            None,
            PROBE,
            "",
            json!({"id": "api.user.login.invalid_credentials_email_username",
                   "message": VERIFICATION_REQUIRED}),
        )
        .await;
        exchange(
            &listener,
            None,
            PROBE,
            "",
            json!({"id": VERIFICATION_REQUIRED, "message": "x".repeat(8192)}),
        )
        .await;
        exchange(
            &listener,
            None,
            "403 Forbidden",
            "",
            json!({"id": VERIFICATION_REQUIRED}),
        )
        .await;
    });
    for status in [
        StatusCode::UNAUTHORIZED,
        StatusCode::UNAUTHORIZED,
        StatusCode::FORBIDDEN,
    ] {
        assert_eq!(
            Client::login(&url, "fixture-user", PASSWORD).await.err(),
            Some(Error::Http(status))
        );
    }
    server.await.unwrap();
}

#[tokio::test]
async fn abandoning_a_challenge_and_rejecting_bad_input_dispatch_no_request() {
    let (listener, url) = fixture().await;
    let server = tokio::spawn(async move {
        exchange(
            &listener,
            None,
            "400 Bad Request",
            "",
            json!({"id": VERIFICATION_REQUIRED}),
        )
        .await;
        listener
    });

    assert_eq!(
        Client::login(&url, "fixture-user", PASSWORD).await.err(),
        Some(Error::MfaRequired(StatusCode::BAD_REQUEST))
    );
    let listener = server.await.unwrap();
    // A caller may abandon the challenge by discarding the result. The API owns
    // no auth state or retry task. Malformed codes are also rejected locally.
    for value in ["", "12345", "abcdef", "１２３４５６"] {
        assert!(matches!(
            Client::login_with_mfa(&url, "fixture-user", PASSWORD, value)
                .await
                .err(),
            Some(Error::InvalidInput(_))
        ));
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(100), listener.accept())
            .await
            .is_err()
    );
}
