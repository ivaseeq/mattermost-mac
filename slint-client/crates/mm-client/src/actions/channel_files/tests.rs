use super::*;
use crate::actions::search_tests::read_request;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{io::AsyncWriteExt, net::TcpListener, time::timeout};

fn post(id: &str, time: i64, files: &[&str]) -> Value {
    json!({
        "id":id, "channel_id":"room", "create_at":time, "delete_at":0, "file_ids":files
    })
}

fn info(id: &str, post: &str, room: &str, name: &str) -> Value {
    json!({
        "id":id, "post_id":post, "channel_id":room, "name":name, "create_at":100, "delete_at":0
    })
}

#[test]
fn history_cutoff_keeps_equal_timestamp_suffix_for_the_next_page() {
    let mut order = Vec::new();
    let mut posts = HashMap::new();
    for i in 0..=HISTORY_PAGE_SIZE {
        let id = format!("post{i}");
        let time = 100 - i.min(28) as i64;
        order.push(id.clone());
        posts.insert(
            id.clone(),
            serde_json::from_value(post(&id, time, &[])).unwrap(),
        );
    }
    let (_, cursor, may_skip_at_boundary) = HistoryPage {
        order,
        posts,
        prev_post_id: String::new(),
    }
    .window("room", None)
    .unwrap();
    assert!(!may_skip_at_boundary);
    let cursor = cursor.unwrap();
    assert_eq!(cursor.post_id, "post27");
    let same = HistoryPage {
        order: vec!["post27".into()],
        prev_post_id: String::new(),
        posts: HashMap::from([(
            "post27".into(),
            serde_json::from_value(post("post27", 73, &[])).unwrap(),
        )]),
    };
    assert!(same.window("room", Some(&cursor)).is_err());
}

#[tokio::test]
async fn channel_files_reads_bounded_history_rechecks_exact_attachment_and_fails_closed_on_revocation()
 {
    timeout(Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = format!("http://{}/", listener.local_addr().unwrap());
        let fixture = tokio::spawn(async move {
            let mut membership_count = 0;
            let mut exact_post_count = 0;
            loop {
                let (mut connection, _) = listener.accept().await.unwrap();
                let (line, _) = read_request(&mut connection).await;
                let mut fields = line.split_whitespace();
                assert_eq!(fields.next(), Some("GET"));
                let url = fields.next().unwrap();
                let (path, query) = url.split_once('?').unwrap_or((url, ""));
                let (status, value) = match path {
                    "/api/v4/users/me" => ("200 OK", json!({"id":"self","username":"self"})),
                    "/api/v4/channels/room" => ("200 OK", json!({
                        "id":"room","team_id":"team","type":"P","name":"room","display_name":"Room"
                    })),
                    "/api/v4/channels/room/members/self" => {
                        membership_count += 1;
                        if membership_count == 8 || membership_count == 10 {
                            ("403 Forbidden", json!({}))
                        } else {
                            ("200 OK", json!({"channel_id":"room","user_id":"self"}))
                        }
                    }
                    "/api/v4/channels/room/posts" => {
                        let params: HashMap<_, _> = query.split('&').map(|pair| pair.split_once('=').unwrap()).collect();
                        assert_eq!(params.get("per_page"), Some(&"31"));
                        assert_eq!(params.get("skipFetchThreads"), Some(&"true"));
                        assert_eq!(params.get("collapsedThreads"), Some(&"false"));
                        match params.get("before").copied() {
                            None => {
                                let order: Vec<_> = (0..31).map(|n| format!("post{n}")).collect();
                                let mut posts = serde_json::Map::new();
                                for (n, id) in order.iter().enumerate() {
                                    let files: &[_] = match n { 0 => &["fileA"], 1 => &["fileB"], 2 => &["denied"], _ => &[] };
                                    let mut row = post(id, 200 - n as i64, files);
                                    if n == 1 {
                                        row["root_id"] = json!("outsidewindow");
                                    }
                                    posts.insert(id.clone(), row);
                                }
                                posts.insert("ignored".into(), post("ignored", 50, &["ignoredfile"]));
                                ("200 OK", json!({"order":order,"posts":posts}))
                            }
                            Some("post29") => ("200 OK", json!({
                                "order":["post30"], "posts":{"post30":post("post30", 170, &[])}
                            })),
                            other => panic!("unexpected cursor {other:?}"),
                        }
                    }
                    "/api/v4/posts/post0/files/info" => ("200 OK", json!([
                        info("fileA","post0","room","Same.pdf"),
                        info("unattached","post0","room","unattached.pdf"),
                        info("wrong","post0","differentRoom","foreign.pdf")
                    ])),
                    "/api/v4/posts/post1/files/info" => ("200 OK", json!([info("fileB","post1","room","Same.pdf")])),
                    "/api/v4/posts/post2/files/info" => ("403 Forbidden", json!({})),
                    "/api/v4/posts/post1" => {
                        exact_post_count += 1;
                        let file_ids: &[_] = if exact_post_count == 1 { &["fileB"] } else { &[] };
                        ("200 OK", post("post1", 199, file_ids))
                    }
                    _ => panic!("unexpected endpoint {path}"),
                };
                let body = value.to_string();
                let reply = format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len());
                connection.write_all(reply.as_bytes()).await.unwrap();
                if membership_count == 10 {
                    break;
                }
            }
        });
        let client = Client::resume(&server, "synthetic-token").await.unwrap();
        let page = client.channel_files_page("team", "room", None).await.unwrap();
        assert_eq!(page.files.iter().map(|file| (
            file.target.file_id.as_str(), file.target.post_id.as_str(), file.name.as_str(), file.thread_reply
        )).collect::<Vec<_>>(), [("fileA","post0","Same.pdf",false), ("fileB","post1","Same.pdf",true)]);
        assert!(matches!(client.channel_files_page("team", "another", page.older.as_ref()).await, Err(Error::InvalidInput(_))));
        let older = client.channel_files_page("team", "room", page.older.as_ref()).await.unwrap();
        assert!(older.files.is_empty() && older.older.is_none());
        assert!(client.confirm_channel_file("team", &page.files[1].target).await.unwrap());
        // Attachment disappears while the last membership read is in flight.
        assert_eq!(client.confirm_channel_file("team", &page.files[1].target).await, Err(Error::Http(StatusCode::FORBIDDEN)));
        assert!(matches!(
            client.channel_files_page("team", "room", None).await,
            Err(Error::Http(StatusCode::FORBIDDEN))
        ));
        fixture.await.unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn channel_files_warns_before_continuing_past_an_oversized_timestamp_group() {
    timeout(Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = format!("http://{}/", listener.local_addr().unwrap());
        let fixture = tokio::spawn(async move {
            let history: Vec<_> = (0..=32)
                .map(|idx| (format!("post{idx}"), format!("file{idx}"), if idx < 32 { 100 } else { 99 }))
                .collect();
            let mut membership_checks = 0;
            let mut history_reads = 0;
            let mut file_reads = HashSet::new();

            loop {
                let (mut connection, _) = listener.accept().await.unwrap();
                let (request, _) = read_request(&mut connection).await;
                let mut fields = request.split_whitespace();
                assert_eq!(fields.next(), Some("GET"));
                let url = fields.next().unwrap();
                let (path, query) = url.split_once('?').unwrap_or((url, ""));
                let body = match path {
                    "/api/v4/users/me" => json!({"id":"self","username":"self"}),
                    "/api/v4/channels/room" => json!({
                        "id":"room","team_id":"team","type":"P","name":"room","display_name":"Room"
                    }),
                    "/api/v4/channels/room/members/self" => {
                        membership_checks += 1;
                        json!({"channel_id":"room","user_id":"self"})
                    }
                    "/api/v4/channels/room/posts" => {
                        history_reads += 1;
                        let params: HashMap<_, _> = query.split('&').map(|part| part.split_once('=').unwrap()).collect();
                        assert_eq!(params.get("per_page"), Some(&"31"));
                        let before = match (history_reads, params.get("before").copied()) {
                            (1, None) => i64::MAX,
                            (2, Some("post30")) => history[30].2,
                            _ => panic!("expected one history read per explicit page"),
                        };
                        let mut order = Vec::new();
                        let mut posts = serde_json::Map::new();
                        for (id, file, time) in history.iter().filter(|(_, _, time)| *time < before).take(31) {
                            order.push(id.clone());
                            posts.insert(id.clone(), post(id, *time, &[file.as_str()]));
                        }
                        json!({"order":order,"posts":posts})
                    }
                    path => {
                        let id = path.strip_prefix("/api/v4/posts/").and_then(|path| path.strip_suffix("/files/info")).unwrap();
                        let (_, file, _) = history.iter().find(|(post_id, _, _)| post_id == id).unwrap();
                        assert!(file_reads.insert(id.to_owned()), "duplicate attachment read");
                        json!([info(file,id,"room","attachment.pdf")])
                    }
                }.to_string();
                let reply = format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len());
                connection.write_all(reply.as_bytes()).await.unwrap();
                if membership_checks == 4 {
                    assert_eq!(history_reads, 2);
                    assert_eq!(file_reads.len(), 32);
                    assert!(!file_reads.contains("post31"));
                    break;
                }
            }
        });
        let client = Client::resume(&server, "synthetic-token").await.unwrap();
        let first = client.channel_files_page("team", "room", None).await.unwrap();
        assert_eq!(first.files.len(), 31);
        assert!(first.may_skip_at_boundary);
        let before = first.older.expect("the user can proceed after the warning");
        let second = client.channel_files_page("team", "room", Some(&before)).await.unwrap();
        assert!(!second.may_skip_at_boundary);
        assert!(second.older.is_none());
        assert_eq!(second.files.len(), 1);
        assert_eq!(second.files[0].target.file_id, "file32");
        fixture.await.unwrap();
    }).await.unwrap();
}
