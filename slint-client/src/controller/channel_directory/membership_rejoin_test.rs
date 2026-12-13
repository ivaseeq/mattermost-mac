use super::*;
use crate::controller::{send_tests::request_with_headers, tests::directory_fixture};
use mm_client::LiveEvent;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
    time::timeout,
};

const MEMBERSHIP: &str = "/api/v4/channels/private/members/viewer";

async fn request(listener: &TcpListener) -> (TcpStream, String, String) {
    let (mut stream, _) = listener.accept().await.unwrap();
    let (headers, _) = request_with_headers(&mut stream).await;
    let mut first = headers.lines().next().unwrap().split_whitespace();
    assert_eq!(first.next(), Some("GET"));
    let path = first.next().unwrap().to_owned();
    (stream, path, headers)
}

async fn reply(mut stream: TcpStream, status: &str, body: Value) {
    let body = body.to_string();
    stream
        .write_all(
            format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
}

async fn directory(ctrl: &mut Controller, listener: &TcpListener, includes_private: bool) {
    ctrl.refresh_directory();
    let (teams, path, _) = request(listener).await;
    assert_eq!(path, "/api/v4/users/me/teams");
    reply(
        teams,
        "200 OK",
        json!([
            {"id":"alpha","name":"alpha","display_name":"Alpha"},
            {"id":"beta","name":"beta","display_name":"Beta"}
        ]),
    )
    .await;
    let channel = |id| json!({"id":id,"name":id,"display_name":id,"type":"P","team_id":"alpha"});
    let mut rooms = vec![channel("neighbor")];
    if includes_private {
        rooms.push(channel("private"));
    }
    let mut paths = Vec::new();
    for _ in 0..2 {
        let (conn, path, _) = request(listener).await;
        let body = match path.as_str() {
            "/api/v4/users/me/channels" => json!(rooms),
            "/api/v4/users/me/teams/alpha/channels/members" => json!([]),
            other => panic!("unexpected directory request {other}"),
        };
        paths.push(path);
        reply(conn, "200 OK", body).await;
    }
    assert_ne!(paths[0], paths[1]);
    let job = ctrl.jobs.join_next().await.unwrap().unwrap();
    assert!(matches!(&job, Job::Directory(_, _, Ok(_))));
    ctrl.complete(job);
}

#[tokio::test]
async fn fast_private_rejoin_requires_exact_membership_and_a_new_directory() {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Revoke {
        Never,
        BeforeProof,
        BeforeCatalog,
    }
    // Exercise a success, a fresh access denial, an invalid 200, and a newer
    // revocation while the independent membership GET is still in flight.
    for (status, user, room, revoke) in [
        ("200 OK", "viewer", "private", Revoke::Never),
        ("403 Forbidden", "viewer", "private", Revoke::Never),
        ("404 Not Found", "viewer", "private", Revoke::Never),
        (
            "503 Service Unavailable",
            "viewer",
            "private",
            Revoke::Never,
        ),
        ("200 OK", "other", "private", Revoke::Never),
        ("200 OK", "viewer", "neighbor", Revoke::Never),
        ("200 OK", "viewer", "private", Revoke::BeforeProof),
        ("200 OK", "viewer", "private", Revoke::BeforeCatalog),
    ] {
        timeout(Duration::from_secs(5), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/", listener.local_addr().unwrap());
            let (client, ()) = tokio::join!(Client::resume(&url, "fixture"), async {
                let (conn, path, _) = request(&listener).await;
                assert_eq!(path, "/api/v4/users/me");
                reply(conn, "200 OK", json!({"id":"viewer","username":"fixture"})).await;
            });
            let mut ctrl = Controller::default();
            ctrl.favorite_pending = true;
            ctrl.install_directory(directory_fixture("alpha", &["private", "neighbor"]));
            ctrl.client = Some(client.unwrap());
            ctrl.channels.view.page = Page::Info;
            ctrl.channels.scope = Some(ctrl.channel_scope(Page::Info));
            ctrl.channels.view.info = Some(ChannelInfo {
                name: "Private".into(),
                header: String::new(),
                purpose: String::new(),
                visibility: ChannelVisibility::Private,
                muted: Some(false),
            });
            ctrl.channel_action(
                ctrl.epoch,
                ctrl.intent,
                Action::SetMuted("private".into(), true),
            );
            let (mute, path, _) = request(&listener).await;
            assert_eq!(path, MEMBERSHIP);
            ctrl.channel_action(ctrl.epoch, ctrl.intent, Action::Show(Page::Closed));
            ctrl.workspace.select_room(Some("neighbor".into()));
            reply(mute, "404 Not Found", json!({})).await;
            let job = ctrl.jobs.join_next().await.unwrap().unwrap();
            assert!(matches!(
                &job,
                Job::Channel(Completion::Write(_, _, Ok(Change::Muted(None))))
            ));
            ctrl.complete(job);
            assert_eq!(ctrl.channel_panel().page, Page::Closed);
            assert!(ctrl.denied.contains_key("private"));
            assert!(ctrl.channels.membership_rechecks.is_empty());

            // Every directory since the 404 includes the (now rejoined)
            // room. Ordinary invalidations must not probe or restore it.
            ctrl.live_event(Some(LiveEvent::RoomsChanged));
            directory(&mut ctrl, &listener, true).await;
            assert!(ctrl.workspace.rooms.iter().all(|row| row.id != "private"));
            ctrl.live_event(Some(LiveEvent::MembershipAdded {
                room: "private".into(),
                team: "beta".into(),
            }));
            ctrl.live_event(Some(LiveEvent::MembershipAdded {
                room: "neighbor".into(),
                team: "alpha".into(),
            }));
            assert!(ctrl.jobs.is_empty());
            let added = LiveEvent::MembershipAdded {
                room: "private".into(),
                team: "alpha".into(),
            };
            ctrl.live_event(Some(added.clone()));
            ctrl.live_event(Some(added));
            assert_eq!(
                ctrl.jobs.len(),
                1,
                "viewer rejoin must start one exact probe"
            );
            let (probe, path, headers) = request(&listener).await;
            assert_eq!(path, MEMBERSHIP);
            assert!(
                headers
                    .to_ascii_lowercase()
                    .contains("cache-control: no-cache, no-store")
            );
            assert!(ctrl.denied.contains_key("private"));
            // A catalog racing ahead of the proof must keep the row hidden.
            directory(&mut ctrl, &listener, true).await;
            assert!(ctrl.workspace.rooms.iter().all(|row| row.id != "private"));
            let previous_directory = ctrl.directory_id;
            if revoke == Revoke::BeforeProof {
                ctrl.live_event(Some(LiveEvent::MembershipChanged(Some("private".into()))));
            }
            reply(probe, status, json!({"channel_id":room,"user_id":user})).await;
            let job = ctrl.jobs.join_next().await.unwrap().unwrap();
            assert!(matches!(
                &job,
                Job::Channel(Completion::MembershipRechecked { .. })
            ));
            ctrl.complete(job);
            if revoke == Revoke::BeforeCatalog {
                ctrl.live_event(Some(LiveEvent::MembershipChanged(Some("private".into()))));
            }
            if status == "200 OK" && user == "viewer" && room == "private" {
                assert_ne!(ctrl.directory_id, previous_directory);
                ctrl.complete(Job::Directory(
                    ctrl.epoch,
                    previous_directory,
                    Ok(directory_fixture("alpha", &["neighbor", "private"])),
                ));
            }
            assert!(ctrl.denied.contains_key("private"));
            assert!(ctrl.workspace.rooms.iter().all(|row| row.id != "private"));
            directory(&mut ctrl, &listener, true).await;
            assert_eq!(
                ctrl.workspace.rooms.iter().any(|row| row.id == "private"),
                status == "200 OK"
                    && user == "viewer"
                    && room == "private"
                    && revoke == Revoke::Never
            );
            assert_eq!(ctrl.workspace.selection.room.as_deref(), Some("neighbor"));
            assert_eq!(ctrl.channel_panel().page, Page::Closed);
            assert!(ctrl.jobs.is_empty());
        })
        .await
        .unwrap();
    }
}
