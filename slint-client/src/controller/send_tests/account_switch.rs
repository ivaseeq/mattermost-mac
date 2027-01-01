//! Loopback fixture and dispatcher regressions for two accounts with identical IDs.

#[path = "account_switch/dispatch.rs"]
mod dispatch;
mod first_manual_add;

use super::{
    Client, ConfirmedSend, LocalState, PendingSend, WAIT, json_reply, read_fixture_request,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    io::ErrorKind,
    sync::{Arc, Mutex},
};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
    sync::oneshot,
    task::{JoinHandle, JoinSet},
    time::timeout,
};

pub(super) const SAME_USER: &str = "uuuuuuuuuuuuuuuuuuuuuuuuuu";
pub(super) const SAME_ROOM: &str = "cccccccccccccccccccccccccc";
pub(super) const SAME_TEAM: &str = "tttttttttttttttttttttttttt";
pub(super) const ORIGINAL: &str = "A submitted once";
pub(super) const A_NEWER: &str = "A newer unsent draft";
pub(super) const B_DRAFT: &str = "B isolated unsent draft";
const TEAMS: &str = "/api/v4/users/me/teams";
const POSTS: &str = "/api/v4/posts";

struct Hold {
    arrived: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

impl Hold {
    async fn pause(self) {
        self.arrived.send(()).unwrap();
        timeout(WAIT * 4, self.release).await.unwrap().unwrap();
    }
}

pub(super) struct Barrier {
    arrived: oneshot::Receiver<()>,
    release: oneshot::Sender<()>,
}

impl Barrier {
    pub(super) async fn arrived(&mut self) {
        timeout(WAIT, &mut self.arrived).await.unwrap().unwrap();
    }

    pub(super) fn release(self) {
        self.release.send(()).unwrap();
    }
}

fn arm(slot: &mut Option<Hold>) -> Barrier {
    assert!(slot.is_none(), "a response barrier is already armed");
    let (arrive, arrived) = oneshot::channel();
    let (release, resume) = oneshot::channel();
    *slot = Some(Hold {
        arrived: arrive,
        release: resume,
    });
    Barrier { arrived, release }
}

#[derive(Default)]
struct State {
    second_user: Option<(&'static str, &'static str, &'static str)>,
    posts: Vec<Value>,
    post_requests: usize,
    next_ack: Option<Hold>,
    next_post_before_count: Option<Hold>,
    next_login: Option<Hold>,
    // Hide the held row until the test has observed the ACK's effect.
    held_post: Option<String>,
    next_directory_401: Option<Hold>,
    next_resumes: VecDeque<Hold>,
    next_resume_401: Option<Hold>,
    next_resume_503: Option<Hold>,
    replacement_for_resume: Option<&'static str>,
    feed_cut: Option<Hold>,
    first_history_failure: Option<oneshot::Sender<()>>,
    history_offline: bool,
}

pub(super) struct Server {
    pub(super) origin: String,
    pub(super) token: &'static str,
    state: Arc<Mutex<State>>,
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl Server {
    pub(super) async fn start(token: &'static str) -> Self {
        Self::start_named(token, "fixture").await
    }

    pub(super) async fn start_named(token: &'static str, username: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        Self::start_listening(listener, token, username)
    }

    fn start_listening(listener: TcpListener, token: &'static str, username: &'static str) -> Self {
        let origin = format!("http://{}/", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(State::default()));
        let requests = state.clone();
        let (stop, mut shutdown) = oneshot::channel();
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    biased;
                    _ = &mut shutdown => {
                        // Sources have stopped. Read the OS backlog directly even
                        // when Tokio has not delivered listener readiness yet.
                        let listener = listener.into_std().unwrap();
                        loop {
                            match listener.accept() {
                                Ok((socket, _)) => {
                                    socket.set_nonblocking(true).unwrap();
                                    let socket = TcpStream::from_std(socket).unwrap();
                                    connections.spawn(serve(socket, token, username, requests.clone()));
                                }
                                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                                Err(error) => panic!("drain loopback fixture backlog: {error}"),
                            }
                        }
                        drop(listener);
                        while let Some(result) = connections.join_next().await {
                            result.unwrap();
                        }
                        return;
                    }
                    completed = connections.join_next(), if !connections.is_empty() => {
                        completed.unwrap().unwrap();
                    }
                    accepted = listener.accept() => {
                        let (socket, _) = accepted.unwrap();
                        connections.spawn(serve(socket, token, username, requests.clone()));
                    }
                }
            }
        });
        Self {
            origin,
            token,
            state,
            stop: Some(stop),
            task,
        }
    }

    pub(super) fn hold_next_ack(&self) -> Barrier {
        arm(&mut self.state.lock().unwrap().next_ack)
    }

    fn cut_feed_and_fail_history(&self) -> (Barrier, oneshot::Receiver<()>) {
        let mut state = self.state.lock().unwrap();
        let (failed, failure) = oneshot::channel();
        assert!(state.first_history_failure.replace(failed).is_none());
        (arm(&mut state.feed_cut), failure)
    }

    pub(super) fn hold_next_login(&self) -> Barrier {
        arm(&mut self.state.lock().unwrap().next_login)
    }

    fn reveal_acked_post(&self) {
        assert!(self.state.lock().unwrap().held_post.take().is_some());
    }

    pub(super) fn hold_next_directory_401(&self) -> Barrier {
        arm(&mut self.state.lock().unwrap().next_directory_401)
    }

    pub(super) fn hold_next_resume_401(&self) -> Barrier {
        arm(&mut self.state.lock().unwrap().next_resume_401)
    }

    fn hold_next_resume_503(&self) -> Barrier {
        arm(&mut self.state.lock().unwrap().next_resume_503)
    }

    pub(super) fn hold_next_resume(&self) -> Barrier {
        let mut hold = None;
        let barrier = arm(&mut hold);
        self.state
            .lock()
            .unwrap()
            .next_resumes
            .push_back(hold.unwrap());
        barrier
    }

    pub(super) fn allow_replacement_resume(&self, replacement: &'static str) {
        assert!(
            self.token != replacement,
            "replacement must use distinct credentials"
        );
        let mut state = self.state.lock().unwrap();
        assert!(state.replacement_for_resume.is_none());
        state.replacement_for_resume = Some(replacement);
    }

    pub(super) fn assert_posts(&self, expected: &[&str]) {
        let (post_requests, posts) = {
            let state = self.state.lock().unwrap();
            (state.post_requests, state.posts.clone())
        };
        assert_eq!(post_requests, expected.len(), "fixture POST count");
        let messages: Vec<_> = posts
            .iter()
            .map(|post| post["message"].as_str().unwrap())
            .collect();
        assert_eq!(messages, expected);
        assert!(
            posts
                .iter()
                .all(|post| post["channel_id"] == SAME_ROOM && post["user_id"] == SAME_USER)
        );
    }

    /// Call after all sources of requests have stopped.
    pub(super) async fn finish_and_assert_posts(mut self, expected: &[&str]) {
        let _ = self.stop.take().unwrap().send(());
        timeout(WAIT, &mut self.task).await.unwrap().unwrap();
        {
            let state = self.state.lock().unwrap();
            assert!(state.next_ack.is_none() && state.next_login.is_none());
            assert!(state.next_directory_401.is_none() && state.next_resume_401.is_none());
            assert!(state.next_resumes.is_empty() && state.next_resume_503.is_none());
            assert!(state.next_post_before_count.is_none());
            assert!(state.feed_cut.is_none() && state.first_history_failure.is_none());
        }
        self.assert_posts(expected);
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Pass stores opened from the real account bindings after their writers are fenced.
pub(super) fn assert_drafts(a: &LocalState, b: &LocalState, b_pending_before: &[PendingSend]) {
    assert_eq!(a.try_draft(SAME_ROOM, None).unwrap(), A_NEWER);
    assert_eq!(b.try_draft(SAME_ROOM, None).unwrap(), B_DRAFT);
    assert_eq!(b.pending_sends().unwrap(), b_pending_before);
}

async fn response(mut socket: TcpStream, status: &str, headers: &str, body: Value) {
    let body = body.to_string();
    let response = format!(
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/json\r\n{headers}Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    // The old worker may cancel an already held response on retirement.
    if let Err(error) = socket.write_all(response.as_bytes()).await {
        assert!(matches!(
            error.kind(),
            std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
        ));
    }
}

async fn serve(mut socket: TcpStream, token: &str, username: &str, state: Arc<Mutex<State>>) {
    // A client can abandon a TCP connection before writing a request.
    // Once any HTTP bytes arrive, the parser still requires a complete request.
    let Some((headers, body)) = read_fixture_request(&mut socket, || true)
        .await
        .expect("loopback fixture HTTP request")
    else {
        return;
    };
    let mut request = headers.lines().next().unwrap().split_whitespace();
    let method = request.next().unwrap();
    let path = request.next().unwrap().split('?').next().unwrap();
    let me = json!({"id": SAME_USER, "username": username, "roles": "system_user"});

    if (method, path) == ("POST", "/api/v4/users/login") {
        let login: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(login["login_id"], "fixture");
        assert_eq!(login["password"], "synthetic-password");
        let hold = state.lock().unwrap().next_login.take();
        if let Some(hold) = hold {
            hold.pause().await;
        }
        response(socket, "200 OK", &format!("Token: {token}\r\n"), me).await;
        return;
    }
    let mut authorization = headers.lines().filter_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("authorization")
            .then(|| value.trim())
    });
    let bearer = authorization
        .next()
        .and_then(|value| value.strip_prefix("Bearer "));
    let (replacement, second_user) = {
        let state = state.lock().unwrap();
        (state.replacement_for_resume, state.second_user)
    };
    let matches_replacement = (method, path) == ("GET", "/api/v4/users/me")
        && replacement.is_some()
        && bearer == replacement;
    assert!(
        authorization.next().is_none(),
        "multiple credentials in fixture request"
    );
    let (user_id, me) = if bearer == Some(token) || matches_replacement {
        (SAME_USER, me)
    } else if let Some((alternate_token, user, name)) = second_user
        && bearer == Some(alternate_token)
    {
        (
            user,
            json!({"id": user, "username": name, "roles": "system_user"}),
        )
    } else {
        panic!("authentication crossed loopback origins");
    };

    if (method, path) == ("POST", POSTS) {
        let payload: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(payload["channel_id"], SAME_ROOM);
        assert!(
            payload["pending_post_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
        );
        assert_eq!(
            payload["pending_post_id"],
            payload["props"]["postroom_pending_id"]
        );
        let before_count = state.lock().unwrap().next_post_before_count.take();
        if let Some(hold) = before_count {
            hold.pause().await;
        }
        let (post, hold) = {
            let mut state = state.lock().unwrap();
            state.post_requests += 1;
            let post = json!({
                "id": format!("{:026x}", state.post_requests),
                "channel_id": SAME_ROOM, "user_id": user_id, "root_id": "",
                "message": payload["message"], "create_at": 9,
                "props": payload["props"], "pending_post_id": payload["pending_post_id"]
            });
            state.posts.push(post.clone());
            let hold = state.next_ack.take();
            if hold.is_some() {
                assert!(state.held_post.is_none());
                state.held_post = Some(post["id"].as_str().unwrap().into());
            }
            (post, hold)
        };
        if let Some(hold) = hold {
            hold.pause().await;
            response(socket, "201 Created", "", post).await;
        } else {
            response(socket, "201 Created", "", post).await;
        }
        return;
    }

    if (method, path) == ("GET", TEAMS) {
        let hold = state.lock().unwrap().next_directory_401.take();
        if let Some(hold) = hold {
            hold.pause().await;
            response(socket, "401 Unauthorized", "", json!({"status_code":401})).await;
        } else {
            json_reply(
                socket,
                json!([{"id":SAME_TEAM,"name":"fixture","display_name":"Fixture"}]),
            )
            .await;
        }
        return;
    }

    if (method, path) == ("GET", "/api/v4/users/me") {
        let (hold, failure) = {
            let mut state = state.lock().unwrap();
            if let Some(hold) = state.next_resume_401.take() {
                (Some(hold), Some(("401 Unauthorized", 401)))
            } else if let Some(hold) = state.next_resume_503.take() {
                (Some(hold), Some(("503 Service Unavailable", 503)))
            } else {
                (state.next_resumes.pop_front(), None)
            }
        };
        if let Some(hold) = hold {
            hold.pause().await;
        }
        if let Some((status, code)) = failure {
            response(socket, status, "", json!({"status_code":code})).await;
        } else {
            json_reply(socket, me).await;
        }
        return;
    }

    let channel = json!({
        "id": SAME_ROOM, "team_id": SAME_TEAM, "name": "shared", "display_name": "Shared",
        "type": "O", "delete_at": 0
    });
    let member = json!({"channel_id":SAME_ROOM,"user_id":user_id,"roles":"channel_user"});
    let json = match (method, path) {
        ("POST", "/api/v4/users/ids") => {
            assert_eq!(
                serde_json::from_str::<Value>(&body).unwrap(),
                json!([user_id])
            );
            json!([me])
        }
        ("GET", "/api/v4/users/me/channels") => json!([channel]),
        ("GET", path) if path == format!("{TEAMS}/{SAME_TEAM}/channels/members") => json!([member]),
        ("GET", path) if path == format!("/api/v4/channels/{SAME_ROOM}") => channel,
        ("GET", path) if path == format!("/api/v4/channels/{SAME_ROOM}/members/{user_id}") => {
            member
        }
        ("GET", path) if path == format!("/api/v4/teams/{SAME_TEAM}/members/{user_id}") => {
            json!({"team_id":SAME_TEAM,"user_id":user_id,"roles":"team_user","delete_at":0})
        }
        ("GET", path) if path == format!("/api/v4/channels/{SAME_ROOM}/posts") => {
            let mut state = state.lock().unwrap();
            if state.history_offline {
                if let Some(failed) = state.first_history_failure.take() {
                    let _ = failed.send(());
                }
                return;
            }
            let visible = state
                .posts
                .iter()
                .filter(|post| post["id"].as_str() != state.held_post.as_deref());
            let order: Vec<_> = visible.clone().rev().map(|post| &post["id"]).collect();
            let posts: serde_json::Map<String, Value> = visible
                .map(|post| (post["id"].as_str().unwrap().into(), post.clone()))
                .collect();
            json!({"order":order,"posts":posts})
        }
        ("POST", "/api/v4/roles/names") => {
            let roles: Vec<String> = serde_json::from_str(&body).unwrap();
            json!(
                roles
                    .into_iter()
                    .map(|name| json!({"name":name,"permissions":["create_post"],"delete_at":0}))
                    .collect::<Vec<_>>()
            )
        }
        ("POST", "/api/v4/channels/members/me/view") => json!({"status":"OK"}),
        ("GET", "/api/v4/users/me/preferences") => json!([]),
        ("GET", path)
            if path == format!("/api/v4/users/{user_id}/teams/{SAME_TEAM}/channels/categories") =>
        {
            let order = ["favorites", "channels", "direct_messages"];
            let categories: Vec<_> = order
                .iter()
                .map(|kind| {
                    json!({
                        "id": kind, "type": kind, "display_name": kind,
                        "user_id": user_id, "team_id": SAME_TEAM,
                        "channel_ids": if *kind == "channels" { vec![SAME_ROOM] } else { vec![] }
                    })
                })
                .collect();
            json!({"order":order,"categories":categories})
        }
        ("GET", "/api/v4/websocket") => {
            let cut = state.lock().unwrap().feed_cut.take();
            if let Some(cut) = cut {
                let key = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("sec-websocket-key")
                            .then(|| value.trim())
                    })
                    .unwrap();
                let accepted =
                    tokio_tungstenite::tungstenite::handshake::derive_accept_key(key.as_bytes());
                socket.write_all(format!(
                    "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {accepted}\r\n\r\n"
                ).as_bytes()).await.unwrap();
                use tokio_tungstenite::{
                    WebSocketStream,
                    tungstenite::{Message, protocol::Role},
                };
                let mut feed = WebSocketStream::from_raw_socket(socket, Role::Server, None).await;
                let Some(Ok(Message::Text(challenge))) = feed.next().await else {
                    panic!("fixture did not receive the feed authentication challenge");
                };
                assert_eq!(
                    serde_json::from_str::<Value>(challenge.as_str()).unwrap()["action"],
                    "authentication_challenge"
                );
                feed.send(Message::Text(r#"{"event":"hello"}"#.into()))
                    .await
                    .unwrap();
                cut.pause().await;
                state.lock().unwrap().history_offline = true;
            } else {
                response(socket, "503 Service Unavailable", "", json!({})).await;
            }
            return;
        }
        _ => panic!("unexpected fixture route: {method} {path}"),
    };
    json_reply(socket, json).await;
}

#[tokio::test]
async fn replacement_resume_is_limited_to_its_own_loopback_origin_and_route() {
    timeout(WAIT * 2, async {
        let b = Server::start(SAME_ROOM).await;
        b.allow_replacement_resume(SAME_TEAM);
        assert!(Client::resume(&b.origin, SAME_TEAM).await.is_ok());
        b.finish_and_assert_posts(&[]).await;

        for (original, replacement, supplied, path) in [
            (SAME_USER, None, SAME_TEAM, "/api/v4/users/me"),
            (SAME_ROOM, Some(SAME_TEAM), SAME_USER, "/api/v4/users/me"),
            (SAME_ROOM, Some(SAME_TEAM), SAME_TEAM, TEAMS),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut client = TcpStream::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            let (socket, _) = listener.accept().await.unwrap();
            let request =
                format!("GET {path} HTTP/1.1\r\nAuthorization: Bearer {supplied}\r\n\r\n");
            client.write_all(request.as_bytes()).await.unwrap();
            client.shutdown().await.unwrap();
            let state = Arc::new(Mutex::new(State {
                replacement_for_resume: replacement,
                ..State::default()
            }));
            let failure = tokio::spawn(serve(socket, original, "fixture", state))
                .await
                .expect_err("the fixture accepted authorization outside its configured scope");
            let panic = failure.into_panic();
            let expected = "authentication crossed loopback origins";
            assert!(
                panic.downcast_ref::<&str>().is_some_and(|s| *s == expected)
                    || panic
                        .downcast_ref::<String>()
                        .is_some_and(|s| s == expected),
                "unexpected failure of the authorization control"
            );
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn account_switch_fixture_accepts_a_closed_empty_connection() {
    timeout(WAIT, async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (socket, _) = listener.accept().await.unwrap();
        let state = Arc::new(Mutex::new(State::default()));
        client.shutdown().await.unwrap();
        serve(socket, "fixture-token", "fixture", state.clone()).await;
        assert_eq!(state.lock().unwrap().post_requests, 0);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn account_switch_fixture_rejects_truncated_headers_and_body() {
    timeout(WAIT, async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        for request in [
            b"POST /api/v4/posts HTTP/1.1\r\nHost: loopback\r\n".as_slice(),
            b"POST /api/v4/posts HTTP/1.1\r\nContent-Length: 2\r\n\r\na".as_slice(),
        ] {
            let mut client = TcpStream::connect(address).await.unwrap();
            let (socket, _) = listener.accept().await.unwrap();
            let state = Arc::new(Mutex::new(State::default()));
            client.write_all(request).await.unwrap();
            client.shutdown().await.unwrap();
            let failure = tokio::spawn(serve(socket, "fixture-token", "fixture", state.clone()))
                .await
                .expect_err("the fixture accepted a truncated request");
            let panic = failure.into_panic();
            let message = panic.downcast::<String>().expect("unexpected panic type");
            assert!(message.contains("UnexpectedEof"), "{message}");
            let expected = format!("EOF after {} bytes", request.len());
            assert!(message.contains(expected.as_str()), "{message}");
            assert_eq!(state.lock().unwrap().post_requests, 0);
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn account_switch_fixture_ack_preserves_newer_draft_and_neighbor_outbox() {
    timeout(WAIT * 2, async {
        let a = Server::start("fixture-a-token").await;
        let b = Server::start("fixture-b-token").await;
        let left = Client::resume(&a.origin, a.token).await.unwrap();
        let right = Client::resume(&b.origin, b.token).await.unwrap();
        assert_ne!(left.server(), right.server());
        assert_eq!(left.me().id, right.me().id);
        assert_eq!(left.rooms(SAME_TEAM).await.unwrap()[0].id, SAME_ROOM);
        assert_eq!(right.rooms(SAME_TEAM).await.unwrap()[0].id, SAME_ROOM);

        let profile = tempfile::tempdir().unwrap();
        let mut a_store = LocalState::open_at(profile.path(), left.server(), SAME_USER).unwrap();
        let mut b_store = LocalState::open_at(profile.path(), right.server(), SAME_USER).unwrap();
        let attempt = PendingSend {
            pending_id: "same-attempt-id".into(),
            channel_id: SAME_ROOM.into(),
            root_id: None,
            body: ORIGINAL.into(),
            file_ids: vec![],
        };
        a_store.set_draft(SAME_ROOM, None, ORIGINAL).unwrap();
        a_store.record_send(&attempt).unwrap();
        b_store.set_draft(SAME_ROOM, None, B_DRAFT).unwrap();
        b_store
            .record_send(&PendingSend {
                body: B_DRAFT.into(),
                ..attempt.clone()
            })
            .unwrap();
        let b_pending = b_store.pending_sends().unwrap();

        let mut ack = a.hold_next_ack();
        let sender = left.clone();
        let send = tokio::spawn(async move {
            sender
                .send(SAME_ROOM, None, ORIGINAL, &attempt.pending_id)
                .await
        });
        ack.arrived().await;
        a.assert_posts(&[ORIGINAL]);
        b.assert_posts(&[]);
        assert!(
            left.recover_send(SAME_ROOM, "same-attempt-id")
                .await
                .unwrap()
                .is_none()
        );
        assert!(right.posts(SAME_ROOM).await.unwrap().is_empty());
        a_store.set_draft(SAME_ROOM, None, A_NEWER).unwrap();

        ack.release();
        let post = send.await.unwrap().unwrap();
        a.reveal_acked_post();
        assert_eq!(post.body, ORIGINAL);
        let receipt = || ConfirmedSend {
            server: left.server(),
            user_id: &post.user_id,
            channel_id: &post.channel_id,
            root_id: None,
            pending_id: &post.pending_id,
        };
        assert!(b_store.confirm_send(receipt()).unwrap().is_none());
        assert!(
            !a_store
                .confirm_send(receipt())
                .unwrap()
                .unwrap()
                .draft_cleared
        );
        assert!(a_store.confirm_send(receipt()).unwrap().is_none());
        assert!(a_store.pending_sends().unwrap().is_empty());
        assert_drafts(&a_store, &b_store, &b_pending);
        assert_eq!(left.posts(SAME_ROOM).await.unwrap().len(), 1);
        a.finish_and_assert_posts(&[ORIGINAL]).await;
        b.finish_and_assert_posts(&[]).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn account_switch_fixture_401_is_held_and_scoped_to_its_original_origin() {
    timeout(WAIT * 2, async {
        let a = Server::start("fixture-a-token").await;
        let b = Server::start("fixture-b-token").await;
        let left = Client::resume(&a.origin, a.token).await.unwrap();
        let right = Client::resume(&b.origin, b.token).await.unwrap();
        let mut denied = a.hold_next_directory_401();
        let old_visit = left.clone();
        let read = tokio::spawn(async move { old_visit.teams().await });
        denied.arrived().await;
        assert_eq!(right.teams().await.unwrap()[0].id, SAME_TEAM);
        assert_eq!(left.teams().await.unwrap()[0].id, SAME_TEAM);
        denied.release();
        assert!(read.await.unwrap().unwrap_err().is_unauthorized());
        assert_eq!(right.teams().await.unwrap()[0].id, SAME_TEAM);
        assert_eq!(left.teams().await.unwrap()[0].id, SAME_TEAM);
        a.assert_posts(&[]);
        b.assert_posts(&[]);
        a.finish_and_assert_posts(&[]).await;
        b.finish_and_assert_posts(&[]).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn shared_catalog_flows_through_dispatcher_and_worker_tasks() {
    use super::{
        credentials::{FakeCatalog, SharedProfile, set_shared_active_if, spawn_with_catalog},
        session_handle,
    };
    use crate::controller::session_binding::Catalog;
    use local_state::SavedSession;

    let a = Server::start("fixture-a-token").await;
    let b = Server::start("fixture-b-token").await;
    let a_handle = session_handle(1, 1);
    let b_handle = session_handle(2, 1);
    let saved = |server: &Server| SavedSession {
        server: server.origin.clone(),
        user_id: SAME_USER.into(),
        token: server.token.into(),
        login_session: false,
    };
    let a_server = a.origin.clone();
    let b_server = b.origin.clone();
    let profile = SharedProfile::new(vec![
        (a_handle.clone(), saved(&a)),
        (b_handle.clone(), saved(&b)),
    ]);

    profile
        .scope(async {
            spawn_with_catalog(async move {
                let catalog = FakeCatalog;
                assert_eq!(catalog.index().unwrap().active, None);
                assert_eq!(set_shared_active_if(&a_handle, None, 0), Some(true));
                let original_a = a_handle.clone();
                let original_b = b_handle.clone();
                spawn_with_catalog(async move {
                    let catalog = FakeCatalog;
                    assert_eq!(catalog.index().unwrap().active, Some(original_a.clone()));
                    assert_eq!(
                        set_shared_active_if(&original_b, Some(&original_a), 1),
                        Some(true)
                    );
                    assert_eq!(
                        set_shared_active_if(&original_a, Some(&original_b), 1),
                        Some(false)
                    );
                    let a = catalog
                        .open_local_state(&original_a, &a_server, SAME_USER)
                        .unwrap()
                        .unwrap();
                    let mut b = catalog
                        .open_local_state(&original_b, &b_server, SAME_USER)
                        .unwrap()
                        .unwrap();
                    b.set_draft(SAME_ROOM, None, B_DRAFT).unwrap();
                    assert!(a.try_draft(SAME_ROOM, None).unwrap().is_empty());
                    assert!(
                        catalog
                            .open_local_state(&original_a, &b_server, SAME_USER)
                            .unwrap()
                            .is_none()
                    );
                })
                .await
                .unwrap();
                let index = catalog.index().unwrap();
                assert_eq!(index.active, Some(b_handle));
                assert_eq!(index.active_revision, 2);
            })
            .await
            .unwrap();
        })
        .await;

    assert!(FakeCatalog.load(&session_handle(1, 1)).unwrap().is_none());
    a.assert_posts(&[]);
    b.assert_posts(&[]);
    a.finish_and_assert_posts(&[]).await;
    b.finish_and_assert_posts(&[]).await;
}

#[tokio::test]
async fn quit_drain_rejects_a_complete_post_waiting_in_the_listener_backlog() {
    use futures_util::FutureExt;
    use std::panic::AssertUnwindSafe;

    timeout(WAIT * 2, async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let token = "quit-backlog-token";
        let body = json!({
            "channel_id": SAME_ROOM,
            "message": ORIGINAL,
            "pending_post_id": "backlog-post",
            "props": {"postroom_pending_id": "backlog-post"}
        })
        .to_string();
        let request = format!(
            "POST {POSTS} HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        client.write_all(request.as_bytes()).await.unwrap();
        client.shutdown().await.unwrap();

        // The listener has never been polled. On this single-threaded runtime
        // finish sends shutdown before the new server task first runs.
        let server = Server::start_listening(listener, token, "fixture");
        let state = server.state.clone();
        let failure = AssertUnwindSafe(server.finish_and_assert_posts(&[]))
            .catch_unwind()
            .await
            .expect_err("the final check accepted a POST in the listener backlog");
        let message = failure.downcast::<String>().expect("unexpected panic type");
        assert!(message.contains("fixture POST count"), "{message}");
        let state = state.lock().unwrap();
        assert_eq!(state.post_requests, 1);
        assert_eq!(state.posts.len(), 1);
        assert_eq!(state.posts[0]["message"], ORIGINAL);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn quit_drain_rejects_a_post_counted_after_finish_starts() {
    use futures_util::FutureExt;
    use std::{future::ready, panic::AssertUnwindSafe};

    let server = Server::start("quit-drain-post-token").await;
    let client = Client::resume(&server.origin, server.token).await.unwrap();
    let mut before_count = arm(&mut server.state.lock().unwrap().next_post_before_count);
    let post = tokio::spawn(async move {
        client
            .send(SAME_ROOM, None, ORIGINAL, "quit-drain-negative-control")
            .await
    });
    before_count.arrived().await;
    server.assert_posts(&[]);

    let finish = AssertUnwindSafe(server.finish_and_assert_posts(&[])).catch_unwind();
    tokio::pin!(finish);
    tokio::select! {
        biased;
        _ = &mut finish => panic!("finish returned before the held POST was released"),
        _ = ready(()) => {}
    }
    before_count.release();
    assert_eq!(
        timeout(WAIT, post).await.unwrap().unwrap().unwrap().body,
        ORIGINAL
    );
    let failure = finish
        .await
        .expect_err("the final check accepted a late POST");
    let message = failure.downcast::<String>().expect("unexpected panic type");
    assert!(message.contains("fixture POST count"), "{message}");
}
