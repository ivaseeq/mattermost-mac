use super::Client;
use serde_json::json;
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    time::timeout,
};

#[tokio::test]
async fn a_boundary_mention_cannot_advance_a_read_into_a_later_reply() {
    timeout(Duration::from_secs(6), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let get = "GET /api/v4/users/reader/teams/team/threads/root HTTP/1.1";
            let put = "PUT /api/v4/users/reader/teams/team/threads/root/read/100 HTTP/1.1";
            let row = |last, viewed, replies, mentions| {
                json!({"id":"root","last_reply_at":last,"last_viewed_at":viewed,
                    "unread_replies":replies,"unread_mentions":mentions})
            };
            let requests = [
                ("GET /api/v4/users/me HTTP/1.1", json!({"id":"reader","username":"fixture"})),
                (get, row(100, 80, 1, 1)),
                (put, row(100, 100, 0, 1)),
                // Already read through the last reply. No second PUT.
                (get, row(100, 100, 0, 1)),
                // The next reply was visible to the server before the request.
                (get, row(101, 80, 2, 1)),
                (put, row(101, 100, 1, 1)),
                // Or it landed after preflight but before the write.
                (get, row(100, 80, 1, 1)),
                (put, row(101, 100, 1, 1)),
                // A newer read from another session also stops at the GET.
                (get, row(110, 110, 0, 0)),
            ];
            for (expected, response) in requests {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut line = String::new();
                socket.read_line(&mut line).await.unwrap();
                assert_eq!(line.trim_end(), expected);
                loop {
                    line.clear();
                    assert!(socket.read_line(&mut line).await.unwrap() > 0);
                    if line == "\r\n" { break; }
                }
                let body = response.to_string();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        let client = Client::resume(&url, "fixture-token").await.unwrap();
        for expected in [(100, 0, 1), (100, 0, 1), (101, 1, 1), (101, 1, 1), (110, 0, 0)] {
            let read = client.mark_followed_thread_read_through("team", "root", 100).await.unwrap();
            assert_eq!((read.last_reply_at, read.unread_replies, read.unread_mentions), expected);
        }
        server.await.unwrap();
    }).await.unwrap();
}
