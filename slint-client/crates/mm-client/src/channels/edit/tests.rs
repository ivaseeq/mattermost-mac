use super::*;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    time::timeout,
};

#[test]
fn edit_limits_count_unicode_scalars_and_allow_clearing() {
    let valid = ChannelText {
        header: "🧰".repeat(1024),
        purpose: "я".repeat(250),
    };
    assert!(valid.valid());
    assert!(
        !ChannelText {
            header: format!("{}x", valid.header),
            ..valid.clone()
        }
        .valid()
    );
    assert!(
        !ChannelText {
            purpose: format!("{}x", valid.purpose),
            ..valid.clone()
        }
        .valid()
    );
    let clear = ChannelText {
        header: String::new(),
        purpose: valid.purpose.clone(),
    };
    assert_eq!(
        serde_json::to_value(TextDelta::between(&valid, clear)).unwrap(),
        json!({"header":""})
    );
}

#[tokio::test]
async fn channel_details_patch_checks_scope_conflict_and_readback() {
    #[derive(Clone, Copy)]
    enum Case {
        Confirm,
        Conflict,
        Denied,
        Transient,
        MembershipMissing,
        Revoked,
        WrongTeam,
    }
    const CHANNEL: &str = "GET /api/v4/channels/room";
    const POSTS: &str = "GET /api/v4/channels/room/posts?per_page=1&skipFetchThreads=true";
    const MEMBER: &str = "GET /api/v4/channels/room/members/viewer";
    const PATCH: &str = "PUT /api/v4/channels/room/patch";
    const OK: &str = "200 OK";
    let channel = |team, header, purpose| json!({"id":"room", "team_id":team, "type":"P", "name":"room", "display_name":"Room", "header":header, "purpose":purpose});
    let member = || json!({"channel_id":"room", "user_id":"viewer"});

    timeout(Duration::from_secs(5), async {
        for case in [
            Case::Confirm, Case::Conflict, Case::Denied, Case::Transient,
            Case::MembershipMissing, Case::Revoked, Case::WrongTeam,
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = format!("http://{}", listener.local_addr().unwrap());
            let fixture = tokio::spawn(async move {
                let mut steps = vec![
                    ("GET /api/v4/users/me", OK, json!({"id":"viewer","username":"fixture"})),
                    (CHANNEL, OK, match case {
                        Case::Conflict => channel("team", "old", "changed by another user"),
                        Case::WrongTeam => channel("other", "old", "description"),
                        _ => channel("team", "old", "description"),
                    }),
                ];
                if !matches!(case, Case::WrongTeam) {
                    steps.push((POSTS, OK, json!({})));
                }
                steps.push(if matches!(case, Case::MembershipMissing) {
                    (MEMBER, "404 Not Found", json!({}))
                } else {
                    (MEMBER, OK, member())
                });
                match case {
                    Case::Confirm => steps.extend([
                        (PATCH, OK, json!({})),
                        (CHANNEL, OK, channel("team", "new", "a concurrent description")),
                        (POSTS, OK, json!({})),
                        (MEMBER, OK, member()),
                    ]),
                    Case::Denied => steps.extend([
                        (PATCH, "403 Forbidden", json!({})),
                        (MEMBER, OK, member()),
                    ]),
                    Case::Transient => steps.extend([
                        (PATCH, "503 Service Unavailable", json!({})),
                        (CHANNEL, OK, channel("team", "old", "description")),
                        (POSTS, OK, json!({})),
                        (MEMBER, OK, member()),
                    ]),
                    Case::Revoked => steps.extend([
                        (PATCH, OK, json!({})),
                        (CHANNEL, "404 Not Found", json!({})),
                        (MEMBER, "404 Not Found", json!({})),
                    ]),
                    Case::Conflict | Case::WrongTeam | Case::MembershipMissing => {}
                }
                for (path, status, response) in steps {
                    let (socket, _) = listener.accept().await.unwrap();
                    let mut socket = BufReader::new(socket);
                    let mut line = String::new();
                    socket.read_line(&mut line).await.unwrap();
                    assert_eq!(line.trim_end(), format!("{path} HTTP/1.1"));
                    let mut cache = false;
                    let mut len = 0;
                    loop {
                        line.clear();
                        assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                        if line == "\r\n" { break; }
                        if let Some(value) = line.strip_prefix("content-length:") {
                            len = value.trim().parse().unwrap();
                        }
                        cache |= line.trim_end() == "cache-control: no-cache, no-store";
                    }
                    if path == PATCH {
                        let mut bytes = vec![0; len];
                        socket.read_exact(&mut bytes).await.unwrap();
                        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), json!({"header":"new"}));
                    } else if path != "GET /api/v4/users/me" {
                        assert!(cache, "{path}");
                    }
                    let response = response.to_string();
                    socket.write_all(format!(
                        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{response}",
                        response.len(),
                    ).as_bytes()).await.unwrap();
                }
            });

            let client = Client::resume(&address, "fixture-token").await.unwrap();
            let old = ChannelText { header: "old".into(), purpose: "description".into() };
            let draft = ChannelText { header: "new".into(), ..old.clone() };
            let result = client.check_channel_edit("team", "room", &old, draft).await.unwrap();
            match (case, result) {
                (Case::Conflict, ChannelEdit::Conflict)
                | (Case::WrongTeam, ChannelEdit::Unavailable)
                | (Case::MembershipMissing, ChannelEdit::MembershipMissing) => {}
                (case, ChannelEdit::Ready(edit)) => {
                    let result = client.confirm_channel_edit(edit).await;
                    match case {
                        Case::Confirm => assert!(matches!(result, Ok(ChannelEdit::Saved(text))
                            if text.header == "new" && text.purpose == "a concurrent description")),
                        Case::Denied => assert_eq!(result.unwrap_err().status(), Some(403)),
                        Case::Transient => assert_eq!(result.unwrap_err().status(), Some(503)),
                        Case::Revoked => assert!(matches!(result, Ok(ChannelEdit::MembershipMissing))),
                        _ => panic!("preflight allowed an invalid write"),
                    }
                }
                (_, result) => panic!("unexpected preflight: {result:?}"),
            }
            fixture.await.unwrap();
        }
    }).await.unwrap();
}
