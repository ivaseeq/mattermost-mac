use super::*;
use crate::actions::search_tests::read_request;
use serde_json::{Value, json};
use tokio::{
    io::AsyncWriteExt,
    net::TcpListener,
    time::{Duration, timeout},
};

#[test]
fn filename_words_do_not_turn_punctuation_into_server_operators() {
    assert_eq!(
        filename_query("from:Отчёт-2026.pdf").unwrap(),
        "from* Отчёт* 2026* pdf*"
    );
    assert!(filename_query("**").is_err());
    assert!(filename_query("file\nname").is_err());
    assert!(filename_query(&"я".repeat(257)).is_err());
}

fn candidate(file: &str, post: &str, room: &str) -> Value {
    json!({"id":file, "post_id":post, "channel_id":room, "name":"unverified candidate name"})
}

fn post(id: &str, room: &str, files: &[&str]) -> Value {
    json!({
        "id":id, "channel_id":room, "file_ids":files, "user_id":"sender",
        "message":"not an output field", "create_at":123, "root_id":"root"
    })
}

fn meta(id: &str, post: &str, room: &str, name: &str) -> Value {
    json!({
        "id":id, "post_id":post, "channel_id":room, "name":name, "delete_at":0, "create_at":123
    })
}

fn room(id: &str, team: &str) -> Value {
    json!({"id":id, "team_id":team, "type":"P", "name":"room", "display_name":"Room"})
}

#[tokio::test]
async fn file_search_checks_metadata_attachment_and_current_membership_in_server_order() {
    timeout(Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = format!("http://{}/", listener.local_addr().unwrap());
        let fixture = tokio::spawn(async move {
            let mut paths = HashSet::new();
            for _ in 0..12 {
                let (mut connection, _) = listener.accept().await.unwrap();
                let (line, bytes) = read_request(&mut connection).await;
                assert!(paths.insert(line.clone()), "duplicate request {line}");
                let (status, value) = match line.as_str() {
                    "GET /api/v4/users/me HTTP/1.1" => ("200 OK", json!({"id":"self","username":"self"})),
                    "POST /api/v4/teams/team/files/search HTTP/1.1" => {
                        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), json!({
                            "terms":"Отчёт* pdf*", "page":2, "per_page":PAGE_SIZE,
                            "is_or_search":false,"include_deleted_channels":false
                        }));
                        ("200 OK", json!({
                            "order":["B","A","gone","other","wrong","revoked"],
                            "file_infos":{
                                "A":candidate("A","alpha","joined"),
                                "B":candidate("B","beta","joined"),
                                "gone":candidate("gone","alpha","joined"),
                                "other":candidate("other","alpha","joined"),
                                "wrong":candidate("wrong","beta","joined"),
                                "revoked":candidate("revoked","private","denied")
                            }
                        }))
                    }
                    "POST /api/v4/posts/ids HTTP/1.1" => {
                        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), json!(["alpha","beta","private"]));
                        ("200 OK", json!([
                            post("alpha","joined",&["A","other"]),
                            post("beta","joined",&["B","wrong"]),
                            post("private","denied",&["revoked"])
                        ]))
                    }
                    "GET /api/v4/files/A/info HTTP/1.1" => ("200 OK", meta("A","alpha","joined","ОТЧЁТ.PDF")),
                    "GET /api/v4/files/B/info HTTP/1.1" => ("200 OK", meta("B","beta","joined","ОТЧЁТ.PDF")),
                    "GET /api/v4/files/other/info HTTP/1.1" => ("200 OK", meta("other","alpha","joined","content-only.txt")),
                    "GET /api/v4/files/wrong/info HTTP/1.1" => ("200 OK", meta("wrong","alpha","joined","Отчёт.pdf")),
                    "GET /api/v4/files/revoked/info HTTP/1.1" => ("200 OK", meta("revoked","private","denied","Отчёт.pdf")),
                    "GET /api/v4/channels/joined/members/self HTTP/1.1" => ("200 OK", json!({"channel_id":"joined","user_id":"self"})),
                    "GET /api/v4/channels/denied/members/self HTTP/1.1" => ("403 Forbidden", json!({})),
                    "GET /api/v4/channels/old/members/self HTTP/1.1" => ("404 Not Found", json!({})),
                    "GET /api/v4/users/me/channels HTTP/1.1" => ("200 OK", json!([
                        room("joined","team"), room("denied","team"), room("old","team"), room("outside","otherTeam")
                    ])),
                    unexpected => panic!("unexpected endpoint {unexpected}"),
                };
                let body = value.to_string();
                let reply = format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len());
                connection.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        let client = Client::resume(&server, "synthetic-token").await.unwrap();
        let found = client
            .search_file_names("team", "Отчёт.pdf", 2, &HashSet::from(["old".into()]))
            .await.unwrap();
        fixture.await.unwrap();
        assert_eq!(found.allowed_rooms, HashSet::from(["joined".into()]));
        assert_eq!(found.order, ["B", "A", "gone", "other", "wrong", "revoked"]);
        assert!(found.can_probe_next);
        assert_eq!(found.hits.iter().map(|hit| (
            hit.target.file_id.as_str(), hit.target.post_id.as_str(), hit.name.as_str(), hit.thread_reply
        )).collect::<Vec<_>>(), [
            ("B","beta","ОТЧЁТ.PDF",true), ("A","alpha","ОТЧЁТ.PDF",true)
        ]);
    }).await.unwrap();
}
