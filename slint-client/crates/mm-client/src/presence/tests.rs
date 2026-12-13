use super::*;
use serde_json::json;
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
};

pub(super) type Exchange = (&'static str, Option<Value>, &'static str, Value);

fn identity(id: &str) -> Value {
    json!({"id":id,"username":id})
}

fn status(id: &str, status: &str, manual: bool, end: i64) -> Value {
    json!({"user_id":id,"status":status,"manual":manual,"dnd_end_time":end})
}

pub(super) fn ok(path: &'static str, body: Value) -> Exchange {
    (path, None, "200 OK", body)
}

pub(super) fn me(id: &str) -> Exchange {
    ok("GET /api/v4/users/me", identity(id))
}

fn read(status: Value) -> Exchange {
    ok("GET /api/v4/users/self-account/status", status)
}

pub(super) async fn fixture(steps: Vec<Exchange>) -> (Client, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}/", listener.local_addr().unwrap());
    let job = tokio::spawn(async move {
        for (expected, payload, status, body) in steps {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            socket.read_line(&mut line).await.unwrap();
            assert_eq!(line.trim_end(), format!("{expected} HTTP/1.1"));
            let mut length = 0;
            loop {
                line.clear();
                assert!(socket.read_line(&mut line).await.unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut bytes = vec![0; length];
            socket.read_exact(&mut bytes).await.unwrap();
            if let Some(payload) = payload {
                assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), payload);
            } else {
                assert!(bytes.is_empty());
            }
            let body = body.to_string();
            let response = format!(
                "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let client = Client::resume(&server, "synthetic-token").await.unwrap();
    (client, job)
}

#[tokio::test]
async fn changes_only_self_after_identity_check_and_uses_independent_readback() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let online = status("self-account", "online", false, 0);
        let dnd = status("self-account", "dnd", true, 0);
        let away = status("self-account", "away", true, 0);
        let (client, fixture) = fixture(vec![
            me("self-account"),
            me("self-account"),
            read(online.clone()),
            me("self-account"),
            read(online),
            (
                "PUT /api/v4/users/self-account/status",
                Some(json!({"user_id":"self-account","status":"dnd"})),
                "200 OK",
                dnd,
            ),
            read(away),
        ])
        .await;
        let before = client.self_presence().await.unwrap();
        let PresenceUpdate::Readback(actual) = client
            .update_self_presence(before, Presence::DoNotDisturb, || true)
            .await
            .unwrap()
        else {
            panic!("expected readback");
        };
        assert_eq!(actual.status, Presence::Away);
        assert!(!actual.confirms(Presence::DoNotDisturb));
        fixture.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn rejects_wrong_identity_and_protected_or_changed_status_before_put() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let online = status("self-account", "online", false, 0);
        for (who, preflight) in [
            ("other-account", None),
            (
                "self-account",
                Some(status("other-account", "online", false, 0)),
            ),
            ("self-account", Some(status("self-account", "ooo", true, 0))),
            (
                "self-account",
                Some(status("self-account", "dnd", true, 1_800_000_000)),
            ),
            (
                "self-account",
                Some(status("self-account", "away", true, 0)),
            ),
        ] {
            let mut steps = vec![
                me("self-account"),
                me("self-account"),
                read(online.clone()),
                me(who),
            ];
            if let Some(value) = preflight {
                steps.push(read(value));
            }
            let (client, fixture) = fixture(steps).await;
            let before = client.self_presence().await.unwrap();
            let result = client
                .update_self_presence(before, Presence::Offline, || panic!("unexpected PUT gate"))
                .await;
            assert!(matches!(
                result,
                Err(Error::InvalidResponse) | Ok(PresenceUpdate::ChangedBeforeWrite(_))
            ));
            fixture.await.unwrap();
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_forbidden_write_is_reported_and_a_stale_session_cannot_send() {
    tokio::time::timeout(Duration::from_secs(5), async {
        for current in [true, false] {
            let away = status("self-account", "away", true, 0);
            let mut steps = vec![
                me("self-account"),
                me("self-account"),
                read(away.clone()),
                me("self-account"),
                read(away),
            ];
            if current {
                steps.push((
                    "PUT /api/v4/users/self-account/status",
                    Some(json!({"user_id":"self-account","status":"offline"})),
                    "403 Forbidden",
                    json!({}),
                ));
            }
            let (client, fixture) = fixture(steps).await;
            let before = client.self_presence().await.unwrap();
            let denied = client
                .update_self_presence(before, Presence::Offline, || current)
                .await
                .unwrap_err();
            if current {
                assert_eq!(denied.status(), Some(403));
            } else {
                assert!(matches!(denied, Error::InvalidInput(_)));
            }
            fixture.await.unwrap();
        }
    })
    .await
    .unwrap();
}

#[test]
fn websocket_invalidation_accepts_only_the_authenticated_accounts_events() {
    let event = |subject, recipient| {
        json!({
            "event":"status_change", "data":{"user_id":subject,"status":"dnd"},
            "broadcast":{"user_id":recipient}
        })
    };
    assert!(is_self_presence_event(&event("me", "me"), "me"));
    assert!(!is_self_presence_event(&event("other", "me"), "me"));
    assert!(!is_self_presence_event(&event("me", "other"), "me"));
    assert!(!is_self_presence_event(&event("", ""), ""));
}

#[tokio::test]
async fn existing_websocket_notifies_on_connect_and_only_self_status() {
    use crate::LiveEvent;
    use futures_util::{SinkExt, StreamExt};
    use tokio::sync::oneshot;
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    tokio::time::timeout(Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = format!("http://{}/", listener.local_addr().unwrap());
        let (release, release_stale_get) = oneshot::channel();
        let (processed, events_drained) = oneshot::channel();
        let fixture = tokio::spawn(async move {
            async fn get(listener: &TcpListener, path: &str) -> tokio::net::TcpStream {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut line = String::new();
                socket.read_line(&mut line).await.unwrap();
                assert_eq!(line.trim_end(), format!("GET /api/v4/{path} HTTP/1.1"));
                loop {
                    line.clear();
                    assert!(socket.read_line(&mut line).await.unwrap() > 0);
                    if line == "\r\n" { return socket.into_inner(); }
                }
            }
            async fn respond(mut socket: tokio::net::TcpStream, body: Value) {
                let response = body.to_string();
                socket.write_all(format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{response}",
                    response.len(),
                ).as_bytes()).await.unwrap();
            }
            respond(get(&listener, "users/me").await, identity("me")).await;

            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(socket).await.unwrap();
            assert!(matches!(socket.next().await, Some(Ok(Message::Text(_)))));
            socket.send(Message::Text(json!({"seq_reply":1,"status":"OK"}).to_string().into())).await.unwrap();
            respond(get(&listener, "users/me").await, identity("me")).await;
            let held = get(&listener, "users/me/status").await;
            for user in ["peer", "me"] {
                socket.send(Message::Text(json!({
                    "event":"status_change","data":{"user_id":user,"status":"away"}
                }).to_string().into())).await.unwrap();
            }
            socket.send(Message::Ping(b"after-events".to_vec().into())).await.unwrap();
            while let Some(frame) = socket.next().await {
                match frame.unwrap() {
                    Message::Ping(_) => socket.flush().await.unwrap(),
                    Message::Pong(payload) if payload.as_ref() == b"after-events" => break,
                    _ => {}
                }
            }
            processed.send(()).unwrap();
            release_stale_get.await.unwrap();
            respond(held, status("me", "online", false, 0)).await;
            // A concurrent self status invalidates the preflight. The only
            // legitimate follow-up is a new read, never a PUT over that status.
            respond(get(&listener, "users/me").await, identity("me")).await;
            respond(get(&listener, "users/me/status").await, status("me", "away", true, 0)).await;
        });
        let client = Client::resume(&server, "synthetic-token").await.unwrap();
        let mut revisions = client.self_presence_changes();
        let mut live = client.subscribe();
        assert_eq!(live.recv().await, Some(LiveEvent::Connected));
        revisions.changed().await.unwrap();
        assert_eq!(*revisions.borrow_and_update(), 1);
        let applying = client.clone();
        let apply = tokio::spawn(async move {
            let online = SelfPresence {status:Presence::Online,manual:false,dnd_end_time:0};
            applying.update_self_presence(online, Presence::DoNotDisturb, || true).await
        });
        events_drained.await.unwrap();
        assert_eq!(*revisions.borrow_and_update(), 2);
        release.send(()).unwrap();
        let result = apply.await.unwrap().unwrap();
        assert_eq!(result, PresenceUpdate::Invalidated);
        assert_eq!(client.self_presence().await.unwrap().status, Presence::Away);
        drop(live);
        fixture.await.unwrap();
    }).await.unwrap();
}
