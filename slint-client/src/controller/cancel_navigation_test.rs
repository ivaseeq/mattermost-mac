use super::{Command, Controller, Draft, Job, Ordering, send_tests, tests};
use serde_json::json;
use std::time::Duration;
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
    time::timeout,
};

const SOURCE: &str = "source";
const TARGET: &str = "target-room";
const POST: &str = "target-post";

#[tokio::test]
async fn add_retires_held_original_and_accepts_a_fresh_open_after_cancel() {
    for member_allowed in [true, false] {
        timeout(Duration::from_secs(5), exercise(member_allowed))
            .await
            .unwrap();
    }
}

async fn exercise(member_allowed: bool) {
    let (server, client) = send_tests::logout_fixture(false).await;
    let user = client.me().id.clone();
    let mut controller = Controller {
        client: Some(client),
        ..Controller::default()
    };
    controller.workspace.selection.team = "alpha".into();
    controller.workspace.select_room(Some(SOURCE.into()));
    controller
        .workspace
        .select_thread(Some("source-root".into()));
    let original = controller.workspace.selection.clone();
    controller.view_ready = Some(original.clone());
    let reply = original.destination(true).unwrap();
    let draft = Draft {
        text: "source reply draft".into(),
        edit: 1,
    };
    controller.workspace.drafts.edit(&reply, draft.clone());

    controller.navigation.store(1, Ordering::Release);
    controller.command(Command::OpenOriginal(0, 1, POST.into(), false));
    let held = accept_original(&server).await;

    // Add advances the shared intent before showing the form. Let the old
    // HTTP job finish before the worker consumes the cancellation command.
    controller.navigation.store(2, Ordering::Release);
    answer_original(&server, held, &user, true).await;
    let late = controller.jobs.join_next().await.unwrap().unwrap();
    assert!(matches!(&late, Job::Original(_, Ok(_))));
    let (reply_tx, settled) = tokio::sync::oneshot::channel();
    controller.command(Command::CancelPendingNavigation {
        epoch: 0,
        intent: 2,
        reply: reply_tx,
    });
    controller.complete(late);
    let settled = settled.await.unwrap().unwrap();
    assert_eq!(settled.intent, 2);
    assert_eq!(settled.selection, original);
    assert_eq!(controller.intent, 2);
    assert_eq!(controller.workspace.selection, original);
    assert_eq!(controller.view_ready.as_ref(), Some(&original));
    assert_eq!(controller.workspace.drafts.entries[&reply], draft);
    assert!(controller.active_context.is_none());
    assert!(controller.open_job.is_none());

    // Cancel leaves the same epoch. Only a fresh click may open the target.
    controller.navigation.store(3, Ordering::Release);
    controller.command(Command::OpenOriginal(0, 3, POST.into(), false));
    let fresh = accept_original(&server).await;
    answer_original(&server, fresh, &user, member_allowed).await;
    send_tests::finish(&mut controller).await;
    assert_eq!(controller.intent, 3);
    if member_allowed {
        assert_eq!(controller.workspace.selection.room.as_deref(), Some(TARGET));
        assert_eq!(controller.active_context.as_deref(), Some(POST));

        // If OpenOriginal already won, confirm what actually landed on the
        // worker so Add and Cancel can display the same route as the controller.
        controller.navigation.store(4, Ordering::Release);
        let (reply_tx, settled) = tokio::sync::oneshot::channel();
        controller.command(Command::CancelPendingNavigation {
            epoch: 0,
            intent: 4,
            reply: reply_tx,
        });
        let settled = settled.await.unwrap().unwrap();
        assert_eq!(settled.intent, 4);
        assert_eq!(settled.selection.room.as_deref(), Some(TARGET));
        assert_eq!(
            settled.history_address.unwrap().context.as_deref(),
            Some(POST)
        );
    } else {
        assert_eq!(controller.workspace.selection, original);
        assert_eq!(
            controller.error,
            "This message is no longer available to this account."
        );
    }
    assert_eq!(controller.workspace.drafts.entries[&reply], draft);
}

pub(super) async fn accept_original(server: &TcpListener) -> TcpStream {
    let (mut stream, _) = server.accept().await.unwrap();
    let (head, _) = send_tests::request_with_headers(&mut stream).await;
    assert!(head.starts_with("GET /chat/api/v4/posts/target-post "));
    stream
}

pub(super) async fn answer_original(
    server: &TcpListener,
    first: TcpStream,
    user: &str,
    member_allowed: bool,
) {
    let room =
        |id| json!({"id": id, "name": id, "display_name": id, "team_id": "alpha", "type": "P"});
    reply_json(
        first,
        json!({"id": POST, "channel_id": TARGET, "user_id": user, "message": "target", "create_at": 1}),
    )
    .await;
    for _ in 0..if member_allowed { 7 } else { 4 } {
        let (mut stream, _) = server.accept().await.unwrap();
        let (head, _) = send_tests::request_with_headers(&mut stream).await;
        let path = head
            .strip_prefix("GET ")
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap();
        let body = match path {
            "/chat/api/v4/channels/target-room" => room(TARGET),
            path if path.starts_with("/chat/api/v4/channels/target-room/posts?") => json!({}),
            path if path == format!("/chat/api/v4/channels/{TARGET}/members/{user}") => {
                if !member_allowed {
                    stream.write_all(
                        b"HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                    ).await.unwrap();
                    continue;
                }
                json!({"channel_id": TARGET, "user_id": user})
            }
            "/chat/api/v4/users/me/teams" => {
                json!([{"id": "alpha", "name": "alpha", "display_name": "Alpha"}])
            }
            "/chat/api/v4/users/me/channels" => json!([room(SOURCE), room(TARGET)]),
            "/chat/api/v4/users/me/teams/alpha/channels/members" => json!([]),
            _ => panic!("unexpected fixture route {path}"),
        };
        reply_json(stream, body).await;
    }
}

pub(super) async fn reply_json(mut stream: TcpStream, body: serde_json::Value) {
    let body = body.to_string();
    stream.write_all(format!(
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    ).as_bytes()).await.unwrap();
}
