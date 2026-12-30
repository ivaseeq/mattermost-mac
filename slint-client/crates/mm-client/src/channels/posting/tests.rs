use super::*;
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::timeout,
};

const ROOM: &str = "GET /api/v4/channels/room";
const MEMBER: &str = "GET /api/v4/channels/room/members/viewer";
const ACCOUNT: &str = "GET /api/v4/users/me";
const TEAM: &str = "GET /api/v4/teams/team/members/viewer";
const ROLES: &str = "POST /api/v4/roles/names";
const ROOT_ID: &str = "abcdefghijklmnopqrstuvwxyz";
const ROOT: &str = "GET /api/v4/posts/abcdefghijklmnopqrstuvwxyz";
const OK: &str = "200 OK";

async fn request(listener: &TcpListener) -> (BufReader<TcpStream>, String, Vec<u8>, bool) {
    let (socket, _) = listener.accept().await.unwrap();
    let mut socket = BufReader::new(socket);
    let mut line = String::new();
    socket.read_line(&mut line).await.unwrap();
    let path = line
        .trim_end()
        .strip_suffix(" HTTP/1.1")
        .unwrap()
        .to_owned();
    let mut fresh = false;
    let mut length = 0;
    loop {
        line.clear();
        assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        let (key, value) = line.trim_end().split_once(':').unwrap();
        if key.eq_ignore_ascii_case("cache-control") {
            fresh = value.trim() == "no-cache, no-store";
        }
        if key.eq_ignore_ascii_case("content-length") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut data = vec![0; length];
    socket.read_exact(&mut data).await.unwrap();
    (socket, path, data, fresh)
}

async fn respond(mut socket: BufReader<TcpStream>, status: &str, json: Value) {
    let content = json.to_string();
    socket.write_all(format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{content}",
        content.len(),
    ).as_bytes()).await.unwrap();
}

async fn step(listener: &TcpListener, expected: &str, status: &str, json: Value) {
    let (socket, method, data, fresh) = request(listener).await;
    assert_eq!(method, expected);
    assert!(data.is_empty());
    assert!(fresh || method == ACCOUNT);
    respond(socket, status, json).await;
}

fn channel(kind: &str, delete_at: i64) -> Value {
    json!({"id":"room","team_id":"team","type":kind,"delete_at":delete_at})
}

fn member() -> Value {
    json!({"channel_id":"room","user_id":"viewer","roles":"policy_guest", "scheme_guest":true})
}

fn role(name: &str, permissions: &[&str], delete_at: i64) -> Value {
    json!({"name":name,"permissions":permissions,"delete_at":delete_at})
}

async fn assignments(listener: &TcpListener) {
    let mut pending = BTreeMap::from([
        (ACCOUNT, json!({"id":"viewer", "roles":"system_guest"})),
        (
            TEAM,
            json!({"team_id":"team","user_id":"viewer", "roles":"team_guest","delete_at":0}),
        ),
    ]);
    for _ in 0..2 {
        let (socket, path, data, fresh) = request(listener).await;
        assert!(data.is_empty() && fresh);
        respond(socket, OK, pending.remove(path.as_str()).unwrap()).await;
    }
}

async fn definitions(listener: &TcpListener, status: &str, roles: Value) {
    let (socket, path, data, fresh) = request(listener).await;
    assert_eq!(path, ROLES);
    assert!(fresh);
    assert_eq!(
        serde_json::from_slice::<Value>(&data).unwrap(),
        json!(["policy_guest", "system_guest", "team_guest"]),
    );
    respond(socket, status, roles).await;
}

#[tokio::test]
async fn posting_role_resolution_uses_scheme_grants_and_scopes_the_public_exception() {
    timeout(Duration::from_secs(5), async {
        for (kind, channel_grant, team_grant, system_grant, deleted_role, result) in [
            ("P", "create_post", "", "", 0, PostingAccess::Allowed),
            ("O", "", "create_post_public", "", 0, PostingAccess::Allowed),
            (
                "P",
                "",
                "create_post_public",
                "",
                0,
                PostingAccess::ReadOnly(PostingRestriction::NoRoleGrant),
            ),
            (
                "O",
                "create_post_public",
                "",
                "",
                0,
                PostingAccess::ReadOnly(PostingRestriction::NoRoleGrant),
            ),
            (
                "P",
                "",
                "manage_system",
                "",
                0,
                PostingAccess::ReadOnly(PostingRestriction::NoRoleGrant),
            ),
            ("P", "", "", "manage_system", 0, PostingAccess::Allowed),
            ("P", "", "create_post", "", 0, PostingAccess::Allowed),
            (
                "O",
                "create_post",
                "",
                "",
                1,
                PostingAccess::ReadOnly(PostingRestriction::NoRoleGrant),
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = format!("http://{}", listener.local_addr().unwrap());
            let fixture = tokio::spawn(async move {
                step(
                    &listener,
                    ACCOUNT,
                    OK,
                    json!({"id":"viewer","username":"guest"}),
                )
                .await;
                step(&listener, ROOM, OK, channel(kind, 0)).await;
                step(&listener, MEMBER, OK, member()).await;
                assignments(&listener).await;
                definitions(
                    &listener,
                    OK,
                    json!([
                        role("team_guest", &[team_grant], 0),
                        role("system_guest", &[system_grant], 0),
                        role("policy_guest", &[channel_grant], deleted_role),
                    ]),
                )
                .await;
            });
            let client = Client::resume(&address, "fixture-token").await.unwrap();
            assert_eq!(
                client.channel_posting_access("team", "room", None).await,
                ChannelPostingAccess {
                    top_level: result,
                    reply: None,
                }
            );
            fixture.await.unwrap();
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn posting_membership_archive_and_unknowns_are_distinct() {
    timeout(Duration::from_secs(5), async {
        for (metadata, membership, expected) in [
            (
                channel("P", 42),
                Some((OK, member())),
                PostingAccess::ReadOnly(PostingRestriction::ArchivedChannel),
            ),
            (
                channel("P", 0),
                Some(("404 Not Found", json!({"id":MISSING_CHANNEL_MEMBER}))),
                PostingAccess::MembershipMissing,
            ),
            (
                channel("O", 0),
                Some(("404 Not Found", json!({}))),
                unknown(Error::Http(StatusCode::NOT_FOUND)),
            ),
            (
                channel("P", 0),
                Some(("403 Forbidden", json!({}))),
                unknown(Error::Http(StatusCode::FORBIDDEN)),
            ),
            (
                channel("P", 0),
                Some((
                    OK,
                    json!({"channel_id":"room","user_id":"other","roles":"policy_guest"}),
                )),
                unknown(Error::InvalidResponse),
            ),
            (
                channel("P", 0),
                Some((
                    OK,
                    json!({"channel_id":"other","user_id":"viewer","roles":"policy_guest"}),
                )),
                unknown(Error::InvalidResponse),
            ),
            (
                json!({"id":"room","team_id":"other","type":"P","delete_at":0}),
                None,
                unknown(Error::InvalidResponse),
            ),
            (
                channel("D", 0),
                None,
                PostingAccess::Unknown(PostingUnknown::UnsupportedChannel),
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = format!("http://{}", listener.local_addr().unwrap());
            let fixture = tokio::spawn(async move {
                step(
                    &listener,
                    ACCOUNT,
                    OK,
                    json!({"id":"viewer","username":"guest"}),
                )
                .await;
                step(&listener, ROOM, OK, metadata).await;
                if let Some((status, data)) = membership {
                    step(&listener, MEMBER, status, data).await;
                }
            });
            let client = Client::resume(&address, "fixture-token").await.unwrap();
            assert_eq!(
                client
                    .channel_posting_access("team", "room", Some(ROOT_ID))
                    .await,
                ChannelPostingAccess {
                    top_level: expected,
                    reply: Some(expected),
                }
            );
            fixture.await.unwrap();
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn posting_incomplete_and_unavailable_role_queries_remain_unknown() {
    timeout(Duration::from_secs(5), async {
        let known = role("team_guest", &[], 0);
        let system = role("system_guest", &[], 0);
        for (status, roles, expected) in [
            (OK, json!([known.clone(), system.clone()]), unknown(Error::InvalidResponse)),
            (OK, json!([known.clone(), system.clone(), known.clone()]), unknown(Error::InvalidResponse)),
            (OK, json!([known.clone(), system.clone(), {"name":"policy_guest", "delete_at":0}]),
                unknown(Error::InvalidResponse)),
            (OK, json!([known.clone(), system.clone(), {"name":"policy_guest", "delete_at":0, "permissions":null}]),
                PostingAccess::ReadOnly(PostingRestriction::NoRoleGrant)),
            ("403 Forbidden", json!({}), unknown(Error::Http(StatusCode::FORBIDDEN))),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = format!("http://{}", listener.local_addr().unwrap());
            let fixture = tokio::spawn(async move {
                step(&listener, ACCOUNT, OK, json!({"id":"viewer","username":"guest"})).await;
                step(&listener, ROOM, OK, channel("P", 0)).await;
                step(&listener, MEMBER, OK, member()).await;
                assignments(&listener).await;
                definitions(&listener, status, roles).await;
            });
            let client = Client::resume(&address, "fixture-token").await.unwrap();
            assert_eq!(client.channel_posting_access("team", "room", Some(ROOT_ID)).await, ChannelPostingAccess {
                top_level: expected,
                reply: Some(expected),
            });
            fixture.await.unwrap();
        }
    }).await.unwrap();
}

#[tokio::test]
async fn posting_reply_preflight_checks_the_exact_visible_root() {
    timeout(Duration::from_secs(5), async {
        let root = |id, room, parent, kind, deleted| {
            json!({
                "id":id, "channel_id":room,"root_id":parent,"type":kind,"delete_at":deleted
            })
        };
        for (status, value, result) in [
            (OK, root(ROOT_ID, "room", "", "", 0), PostingAccess::Allowed),
            (
                OK,
                root(ROOT_ID, "other", "", "", 0),
                PostingAccess::ReadOnly(PostingRestriction::InvalidReplyRoot),
            ),
            (
                OK,
                root(ROOT_ID, "room", "parent", "", 0),
                PostingAccess::ReadOnly(PostingRestriction::InvalidReplyRoot),
            ),
            (
                OK,
                root(ROOT_ID, "room", "", "burn_on_read", 0),
                PostingAccess::ReadOnly(PostingRestriction::BurnOnReadRoot),
            ),
            (
                OK,
                root(ROOT_ID, "room", "", "", 1),
                PostingAccess::ReadOnly(PostingRestriction::InvalidReplyRoot),
            ),
            (
                OK,
                root("other", "room", "", "", 0),
                unknown(Error::InvalidResponse),
            ),
            (
                "404 Not Found",
                json!({}),
                unknown(Error::Http(StatusCode::NOT_FOUND)),
            ),
            (
                "403 Forbidden",
                json!({}),
                unknown(Error::Http(StatusCode::FORBIDDEN)),
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = format!("http://{}", listener.local_addr().unwrap());
            let fixture = tokio::spawn(async move {
                step(
                    &listener,
                    ACCOUNT,
                    OK,
                    json!({"id":"viewer","username":"guest"}),
                )
                .await;
                step(&listener, ROOM, OK, channel("P", 0)).await;
                step(&listener, MEMBER, OK, member()).await;
                assignments(&listener).await;
                definitions(
                    &listener,
                    OK,
                    json!([
                        role("team_guest", &[], 0),
                        role("system_guest", &[], 0),
                        role("policy_guest", &["create_post"], 0),
                    ]),
                )
                .await;
                step(&listener, ROOT, status, value).await;
            });
            let client = Client::resume(&address, "fixture-token").await.unwrap();
            assert_eq!(
                client
                    .channel_posting_access("team", "room", Some(ROOT_ID))
                    .await,
                ChannelPostingAccess {
                    top_level: PostingAccess::Allowed,
                    reply: Some(result),
                }
            );
            fixture.await.unwrap();
        }
    })
    .await
    .unwrap();
}
