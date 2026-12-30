use super::*;
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    task::JoinHandle,
    time::timeout,
};

const ROOT: &str = "/api/v4/users/viewer/teams/team/channels/categories";
const JOINED: &str = "/api/v4/users/viewer/teams/team/channels";
const PREFERENCES: &str = "/api/v4/users/viewer/preferences/favorite_channel";
const MEMBER: &str = "/api/v4/channels/room/members/viewer";

fn row(kind: &str, id: &str, rooms: &[&str]) -> Value {
    json!({
        "id": id, "type": kind, "display_name": id, "user_id": "viewer",
        "team_id": "team", "channel_ids": rooms, "collapsed": false, "muted": false,
        "sorting": "manual", "sort_order": 0
    })
}

fn catalog(source: &[&str], destination: &[&str]) -> Value {
    json!({
        "order": ["fav", "source", "dest", "channels", "dm"],
        "categories": [
            row("channels", "channels", &[]), row("custom", "source", source),
            row("favorites", "fav", &["favorite"]), row("custom", "dest", destination),
            row("direct_messages", "dm", &["direct"]),
        ]
    })
}

fn categories(value: &mut Value) -> &mut Vec<Value> {
    value["categories"].as_array_mut().unwrap()
}

fn joined() -> Value {
    let entry = |id| {
        json!({
            "id":id, "type":"P", "name":id, "display_name":id, "team_id":"team"
        })
    };
    json!([entry("room"), entry("keep-source"), entry("keep-dest")])
}

struct Step {
    method: Method,
    path: String,
    request: Option<Value>,
    status: &'static str,
    response: Value,
}

fn get(path: &str, response: Value) -> Step {
    Step {
        method: Method::GET,
        path: path.into(),
        request: None,
        status: "200 OK",
        response,
    }
}

fn write(method: Method, suffix: &str, request: Option<Value>, response: Value) -> Step {
    Step {
        method,
        path: format!("{ROOT}{suffix}"),
        request,
        status: "200 OK",
        response,
    }
}

fn sent(mut row: Value) -> Value {
    row.as_object_mut().unwrap().remove("sort_order");
    row
}

async fn server(steps: Vec<Step>) -> (Client, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let fixture = tokio::spawn(async move {
        let me = get(
            "/api/v4/users/me",
            json!({"id":"viewer","username":"fixture"}),
        );
        for step in std::iter::once(me).chain(steps) {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            socket.read_line(&mut line).await.unwrap();
            assert_eq!(
                line.trim_end(),
                format!("{} {} HTTP/1.1", step.method, step.path)
            );
            let mut len = 0;
            let mut fresh = false;
            loop {
                line.clear();
                assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                let (name, value) = line.trim_end().split_once(':').unwrap();
                if name.eq_ignore_ascii_case("content-length") {
                    len = value.trim().parse().unwrap();
                }
                if name.eq_ignore_ascii_case("cache-control") {
                    fresh = value.trim() == "no-cache, no-store";
                }
            }
            if step.method == Method::GET && step.path != "/api/v4/users/me" {
                assert!(fresh, "expected an uncached request for {}", step.path);
            }
            if let Some(expected) = step.request {
                let mut bytes = vec![0; len];
                socket.read_exact(&mut bytes).await.unwrap();
                assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), expected);
            } else {
                assert_eq!(len, 0);
            }
            let body = step.response.to_string();
            socket.write_all(format!(
                "HTTP/1.1 {}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                step.status, body.len(), body,
            ).as_bytes()).await.unwrap();
        }
    });
    let client = Client::resume(&address, "fixture-token").await.unwrap();
    (client, fixture)
}

#[tokio::test]
async fn personal_category_create_rename_collapse_and_delete_are_scoped_and_confirmed() {
    timeout(Duration::from_secs(5), async {
        let base = catalog(&[], &[]);
        let mut created = base.clone();
        let mut row = row("custom", "published", &[]);
        row["display_name"] = json!("Заметки");
        categories(&mut created).push(row.clone());
        created["order"]
            .as_array_mut()
            .unwrap()
            .insert(1, json!("published"));
        let mut renamed = created.clone();
        let ack = row.clone();
        row["display_name"] = json!("Notes");
        *categories(&mut renamed).last_mut().unwrap() = row.clone();
        let mut collapsed = renamed.clone();
        let rename_body = sent(row.clone());
        row["collapsed"] = json!(true);
        *categories(&mut collapsed).last_mut().unwrap() = row.clone();

        let (client, fixture) = server(vec![
            get(ROOT, base.clone()),
            get(ROOT, base.clone()),
            write(
                Method::POST,
                "",
                Some(json!({
                    "type":"custom", "user_id":"viewer", "team_id":"team", "display_name":"Заметки",
                    "sorting":"manual", "channel_ids":[], "collapsed":false, "muted":false,
                })),
                ack,
            ),
            get(ROOT, created.clone()),
            get(ROOT, created),
            write(Method::PUT, "/published", Some(rename_body), json!({})),
            get(ROOT, renamed.clone()),
            get(ROOT, renamed),
            write(Method::PUT, "/published", Some(sent(row)), json!({})),
            get(ROOT, collapsed.clone()),
            get(ROOT, collapsed),
            write(Method::DELETE, "/published", None, json!({"status":"OK"})),
            get(ROOT, base.clone()),
        ])
        .await;

        let initial = client.sidebar_categories("team").await.unwrap();
        assert_eq!(initial.categories()[0].id, "fav");
        let update = client
            .change_sidebar_categories(
                &initial,
                SidebarCategoryChange::Create {
                    name: " Заметки ".into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(update.created_id.as_deref(), Some("published"));
        let update = client
            .change_sidebar_categories(
                &update.catalog,
                SidebarCategoryChange::Rename {
                    id: "published".into(),
                    name: "Notes".into(),
                },
            )
            .await
            .unwrap();
        let update = client
            .change_sidebar_categories(
                &update.catalog,
                SidebarCategoryChange::SetCollapsed {
                    id: "published".into(),
                    collapsed: true,
                },
            )
            .await
            .unwrap();
        assert!(
            find(update.catalog.categories(), "published")
                .unwrap()
                .collapsed
        );
        let update = client
            .change_sidebar_categories(
                &update.catalog,
                SidebarCategoryChange::Delete {
                    id: "published".into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(update.catalog.categories(), initial.categories());
        fixture.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn category_move_transfers_one_joined_channel_and_preserves_favorites_and_order() {
    timeout(Duration::from_secs(5), async {
        let base = catalog(&["room", "keep-source"], &["keep-dest"]);
        let moved = catalog(&["keep-source"], &["keep-dest", "room"]);
        let move_body = json!([
            sent(row("custom", "source", &["keep-source"])),
            sent(row("custom", "dest", &["keep-dest", "room"])),
        ]);
        let order = json!(["fav", "dest", "source", "channels", "dm"]);
        let mut reordered = moved.clone();
        reordered["order"] = order.clone();
        let (client, fixture) = server(vec![
            get(ROOT, base.clone()),
            get(JOINED, joined()),
            get(
                PREFERENCES,
                json!([{"user_id":"viewer","category":"favorite_channel",
                "name":"favorite","value":"true"}]),
            ),
            get(MEMBER, json!({"channel_id":"room","user_id":"viewer"})),
            get(ROOT, base),
            write(Method::PUT, "", Some(move_body), json!([])),
            get(ROOT, moved.clone()),
            get(ROOT, moved),
            write(Method::PUT, "/order", Some(order.clone()), order),
            get(ROOT, reordered),
        ])
        .await;

        let base = client.sidebar_categories("team").await.unwrap();
        let moved = client
            .change_sidebar_categories(
                &base,
                SidebarCategoryChange::MoveChannel {
                    channel_id: "room".into(),
                    destination_id: "dest".into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(moved.catalog.categories()[0], base.categories()[0]);
        let order = ["fav", "dest", "source", "channels", "dm"]
            .map(String::from)
            .to_vec();
        let updated = client
            .change_sidebar_categories(
                &moved.catalog,
                SidebarCategoryChange::Reorder { ids: order.clone() },
            )
            .await
            .unwrap();
        assert!(
            updated
                .catalog
                .categories()
                .iter()
                .map(|row| &row.id)
                .eq(&order)
        );
        fixture.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn category_favorite_overlay_preserves_personal_placement_and_unrelated_edits() {
    timeout(Duration::from_secs(5), async {
        let mut base = catalog(&["room"], &[]);
        base["categories"][2]["channel_ids"] = json!(["room", "favorite"]);
        let mut changed = base.clone();
        changed["categories"][3]["display_name"] = json!("Renamed");
        let mut duplicate = base.clone();
        duplicate["categories"][2]["channel_ids"] = json!(["room", "room"]);
        let (client, fixture) = server(vec![
            get(ROOT, base.clone()),
            get(ROOT, base),
            write(
                Method::PUT,
                "/dest",
                Some(sent(changed["categories"][3].clone())),
                json!({}),
            ),
            get(ROOT, changed),
            get(ROOT, duplicate),
        ])
        .await;
        let baseline = client.sidebar_categories("team").await.unwrap();
        assert_eq!(baseline.categories()[0].channel_ids, ["room", "favorite"]);
        assert_eq!(baseline.categories()[1].channel_ids, ["room"]);
        // Never send a whole-channel list that could clear a personal favorite.
        assert!(matches!(
            client
                .change_sidebar_categories(
                    &baseline,
                    SidebarCategoryChange::SetCollapsed {
                        id: "source".into(),
                        collapsed: true,
                    }
                )
                .await,
            Err(SidebarCategoryError::Unsupported(_))
        ));
        let updated = client
            .change_sidebar_categories(
                &baseline,
                SidebarCategoryChange::Rename {
                    id: "dest".into(),
                    name: "Renamed".into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            updated.catalog.categories()[..2],
            baseline.categories()[..2]
        );
        assert_eq!(updated.catalog.categories()[2].display_name, "Renamed");
        assert!(matches!(
            client.sidebar_categories("team").await,
            Err(Error::InvalidResponse)
        ));
        fixture.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn category_preflight_rejects_scope_duplicates_stale_state_and_unsafe_moves() {
    timeout(Duration::from_secs(5), async {
        let base = catalog(&["room"], &[]);
        let mut changed = base.clone();
        changed["categories"][1]["collapsed"] = json!(true);
        let mut malformed = base.clone();
        malformed["categories"][3]["channel_ids"] = json!(["room"]);
        let mut foreign = base.clone();
        foreign["categories"][1]["user_id"] = json!("other");
        let (client, fixture) = server(vec![
            get(ROOT, base.clone()),
            get(ROOT, changed),
            get(ROOT, malformed),
            get(ROOT, foreign),
        ])
        .await;
        let baseline = client.sidebar_categories("team").await.unwrap();
        for change in [
            SidebarCategoryChange::Delete { id: "fav".into() },
            SidebarCategoryChange::SetCollapsed {
                id: "fav".into(),
                collapsed: true,
            },
            SidebarCategoryChange::MoveChannel {
                channel_id: "favorite".into(),
                destination_id: "dest".into(),
            },
        ] {
            assert!(matches!(
                client.change_sidebar_categories(&baseline, change).await,
                Err(SidebarCategoryError::Unsupported(_))
            ));
        }
        assert!(matches!(
            client
                .change_sidebar_categories(
                    &baseline,
                    SidebarCategoryChange::Reorder {
                        ids: ["fav", "fav", "dest", "channels", "dm"]
                            .map(String::from)
                            .to_vec()
                    }
                )
                .await,
            Err(SidebarCategoryError::Invalid(_))
        ));

        let (other, other_fixture) = server(vec![]).await;
        assert!(matches!(
            other
                .change_sidebar_categories(
                    &baseline,
                    SidebarCategoryChange::Delete { id: "dest".into() }
                )
                .await,
            Err(SidebarCategoryError::Invalid(_))
        ));
        other_fixture.await.unwrap();

        assert!(matches!(
            client
                .change_sidebar_categories(
                    &baseline,
                    SidebarCategoryChange::Delete { id: "dest".into() }
                )
                .await,
            Err(SidebarCategoryError::Conflict)
        ));
        assert!(matches!(
            client.sidebar_categories("team").await,
            Err(Error::InvalidResponse)
        ));
        assert!(matches!(
            client.sidebar_categories("team").await,
            Err(Error::InvalidResponse)
        ));
        fixture.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn category_write_denial_and_mismatching_readback_are_distinguished() {
    timeout(Duration::from_secs(5), async {
        for denied in [true, false] {
            let base = catalog(&[], &[]);
            let mut put = write(
                Method::PUT,
                "/dest",
                Some(sent(row("custom", "dest", &[]))),
                json!({}),
            );
            put.request.as_mut().unwrap()["collapsed"] = json!(true);
            if denied {
                put.status = "403 Forbidden";
            }
            let mut steps = vec![get(ROOT, base.clone()), get(ROOT, base.clone()), put];
            if !denied {
                steps.push(get(ROOT, base));
            }
            let (client, fixture) = server(steps).await;
            let original = client.sidebar_categories("team").await.unwrap();
            let error = client
                .change_sidebar_categories(
                    &original,
                    SidebarCategoryChange::SetCollapsed {
                        id: "dest".into(),
                        collapsed: true,
                    },
                )
                .await
                .unwrap_err();
            if denied {
                assert!(
                    matches!(error, SidebarCategoryError::Api(error) if error.status() == Some(403))
                );
            } else {
                assert_eq!(
                    error,
                    SidebarCategoryError::Unconfirmed(Error::InvalidResponse)
                );
            }
            fixture.await.unwrap();
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn category_move_does_not_remove_an_explicit_unfavorite_preference() {
    timeout(Duration::from_secs(5), async {
        let (client, fixture) = server(vec![
            get(ROOT, catalog(&["room"], &[])),
            get(JOINED, joined()),
            get(
                PREFERENCES,
                json!([{"user_id":"viewer","category":"favorite_channel",
                "name":"room","value":"false"}]),
            ),
        ])
        .await;
        let original = client.sidebar_categories("team").await.unwrap();
        assert!(matches!(
            client
                .change_sidebar_categories(
                    &original,
                    SidebarCategoryChange::MoveChannel {
                        channel_id: "room".into(),
                        destination_id: "dest".into(),
                    }
                )
                .await,
            Err(SidebarCategoryError::Unsupported(_))
        ));
        fixture.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn category_move_cannot_apply_after_membership_is_revoked() {
    timeout(Duration::from_secs(5), async {
        let mut member = get(MEMBER, json!({}));
        member.status = "404 Not Found";
        let (client, fixture) = server(vec![
            get(ROOT, catalog(&["room"], &[])),
            get(JOINED, joined()),
            get(PREFERENCES, json!(null)),
            member,
        ])
        .await;
        let original = client.sidebar_categories("team").await.unwrap();
        let error = client
            .change_sidebar_categories(
                &original,
                SidebarCategoryChange::MoveChannel {
                    channel_id: "room".into(),
                    destination_id: "dest".into(),
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error, SidebarCategoryError::MembershipMissing);
        fixture.await.unwrap();
    })
    .await
    .unwrap();
}
