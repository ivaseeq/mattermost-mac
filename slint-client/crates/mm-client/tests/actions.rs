// Run against a disposable loopback Mattermost instance with two test accounts.
use futures_util::FutureExt;
use mm_client::{Client, Error};
use reqwest::{Method, StatusCode, redirect};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::time::{SystemTime, UNIX_EPOCH};
use url::Url;

async fn fixture_request<T: DeserializeOwned>(
    http: &reqwest::Client,
    base: &Url,
    token: &str,
    method: Method,
    path: &str,
    payload: Option<Value>,
) -> T {
    let mut request = http
        .request(method, base.join(&format!("api/v4/{path}")).unwrap())
        .bearer_auth(token);
    if let Some(payload) = payload {
        request = request.json(&payload);
    }
    let response = request.send().await.expect("fixture request");
    assert!(
        response.status().is_success(),
        "fixture status {}",
        response.status()
    );
    response.json().await.expect("fixture JSON")
}

#[tokio::test]
#[ignore = "requires synthetic Mattermost credentials"]
async fn search_saved_and_open_original_respect_membership() {
    let environment = |key: &str| std::env::var(key).unwrap_or_else(|_| panic!("Missing {key}"));
    let base = Url::parse(&environment("MM_TEST_URL")).expect("fixture URL");
    assert!(matches!(
        base.host_str(),
        Some("127.0.0.1" | "[::1]" | "localhost")
    ));
    assert!(base.path() == "/" && base.username().is_empty() && base.password().is_none());
    let token_a = environment("MM_TEST_TOKEN_A");
    let token_b = environment("MM_TEST_TOKEN_B");
    let team = environment("MM_TEST_TEAM");
    let a = Client::resume(base.as_str(), &token_a).await.unwrap();
    let b = Client::resume(base.as_str(), &token_b).await.unwrap();
    assert_ne!(a.me().id, b.me().id);

    let http = reqwest::Client::builder()
        .redirect(redirect::Policy::none())
        .no_proxy()
        .build()
        .unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let create = |visibility, suffix| {
        fixture_request::<Value>(
            &http,
            &base,
            &token_a,
            Method::POST,
            "channels",
            Some(json!({
                "name": format!("postroom-actions-{suffix}-{nonce}"),
                "display_name": format!("Postroom actions {suffix}"),
                "team_id": team,
                "type": visibility,
            })),
        )
    };
    let private = create("P", "private").await;
    let public = create("O", "public").await;
    let private_id = private["id"].as_str().unwrap();
    let public_id = public["id"].as_str().unwrap();
    let _: Value = fixture_request(
        &http,
        &base,
        &token_a,
        Method::POST,
        &format!("channels/{public_id}/members"),
        Some(json!({"user_id": b.me().id})),
    )
    .await;

    let mut owned_posts = Vec::new();
    let check = std::panic::AssertUnwindSafe(async {
        let public_term = format!("actionpublic{nonce}");
        let private_term = format!("actionprivate{nonce}");
        let earlier = b
            .send(
                public_id,
                None,
                "Earlier context",
                &format!("earlier-{nonce}"),
            )
            .await
            .unwrap();
        let root = b
            .send(public_id, None, &public_term, &format!("root-{nonce}"))
            .await
            .unwrap();
        let reply = b
            .send(
                public_id,
                Some(&root.id),
                &public_term,
                &format!("reply-{nonce}"),
            )
            .await
            .unwrap();
        let later = b
            .send(public_id, None, "Later context", &format!("later-{nonce}"))
            .await
            .unwrap();
        let private_post = a
            .send(private_id, None, &private_term, &format!("private-{nonce}"))
            .await
            .unwrap();

        owned_posts.extend([reply.id.clone(), private_post.id.clone()]);
        let hits = a.search_posts(&public_term, 0).await.unwrap();
        assert!(hits.posts.iter().any(|post| post.id == root.id));
        assert!(hits.posts.iter().any(|post| post.id == reply.id));
        assert!(
            a.search_posts(&private_term, 0)
                .await
                .unwrap()
                .posts
                .iter()
                .any(|post| post.id == private_post.id)
        );
        assert!(
            b.search_posts(&private_term, 0)
                .await
                .unwrap()
                .posts
                .is_empty()
        );
        let private_link = a.post_permalink(&private_post.id).unwrap();
        let linked_id = b.message_id_from_link(&private_link).unwrap();
        assert_eq!(linked_id, private_post.id);
        assert!(matches!(
            b.open_original(&linked_id).await,
            Err(Error::Http(StatusCode::FORBIDDEN | StatusCode::NOT_FOUND))
        ));

        a.set_post_saved(&reply.id, true).await.unwrap();
        a.set_post_saved(&private_post.id, true).await.unwrap();
        let flags_a = a.saved_post_ids().await.unwrap();
        let flags_b = b.saved_post_ids().await.unwrap();
        assert!(flags_a.contains(&reply.id) && flags_a.contains(&private_post.id));
        assert!(!flags_b.contains(&reply.id) && !flags_b.contains(&private_post.id));
        assert!(
            a.saved_posts(0)
                .await
                .unwrap()
                .posts
                .iter()
                .any(|post| post.id == private_post.id)
        );

        let reply_link = b.post_permalink(&reply.id).unwrap();
        let reply_target = a.message_id_from_link(&reply_link).unwrap();
        assert_eq!(reply_target, reply.id);
        let context = a.open_original(&reply_target).await.unwrap();
        assert_eq!(context.post.id, reply.id);
        assert_eq!(context.post.root_id, root.id);
        assert_eq!(context.team_id, team);
        assert!(context.timeline.iter().any(|post| post.id == root.id));
        assert!(context.timeline.iter().any(|post| post.id == earlier.id));
        assert!(context.timeline.iter().any(|post| post.id == later.id));
        assert!(
            context
                .timeline
                .windows(2)
                .all(|pair| pair[0].created_at <= pair[1].created_at)
        );

        assert!(
            context
                .timeline
                .iter()
                .all(|post| post.channel_id == public_id && post.root_id.is_empty())
        );
        assert!(context.thread.iter().any(|post| post.id == reply.id));
        assert!(context.thread.iter().any(|post| post.id == root.id));

        let context = a.open_original(&private_post.id).await.unwrap();
        assert_eq!(context.post.channel_id, private_id);
        assert!(context.thread.is_empty());

        let _: Value = fixture_request(
            &http,
            &base,
            &token_a,
            Method::POST,
            &format!("channels/{private_id}/members"),
            Some(json!({"user_id": b.me().id})),
        )
        .await;
        b.set_post_saved(&private_post.id, true).await.unwrap();
        assert!(
            b.saved_posts(0)
                .await
                .unwrap()
                .posts
                .iter()
                .any(|post| post.id == private_post.id)
        );
        let _: Value = fixture_request(
            &http,
            &base,
            &token_a,
            Method::DELETE,
            &format!("channels/{private_id}/members/{}", b.me().id),
            None,
        )
        .await;
        assert!(
            !b.saved_posts(0)
                .await
                .unwrap()
                .posts
                .iter()
                .any(|post| post.id == private_post.id)
        );
        assert!(b.open_original(&linked_id).await.is_err());
        assert!(
            b.search_posts(&private_term, 0)
                .await
                .unwrap()
                .posts
                .is_empty()
        );

        b.set_post_saved(&private_post.id, false).await.unwrap();

        for post in [reply, private_post] {
            a.set_post_saved(&post.id, false).await.unwrap();
            assert!(!a.saved_post_ids().await.unwrap().contains(&post.id));
        }

        let _: Value = fixture_request(
            &http,
            &base,
            &token_b,
            Method::DELETE,
            &format!("posts/{}", root.id),
            None,
        )
        .await;
        // The other account parked this exact window. A batch reread after
        // an edit and an anchor deletion must not reuse search-index snippets.
        let parked = [
            (later.id.clone(), public_id.to_owned()),
            (root.id.clone(), public_id.to_owned()),
            (earlier.id.clone(), public_id.to_owned()),
        ];
        let edited = b
            .edit_post(public_id, &earlier.id, &earlier.body, "Corrected context")
            .await
            .unwrap();
        let refreshed = a.refresh_search_results(&parked).await.unwrap();
        assert_eq!(refreshed.len(), 2);
        assert_eq!(refreshed[0].id, later.id);
        assert_eq!(refreshed[1].id, earlier.id);
        assert_eq!(refreshed[1].body, "Corrected context");
        assert_eq!(refreshed[1].edited_at, edited.edited_at);

        let (fallback, anchor_gone) = b
            .refresh_anchored_timeline(public_id, &root.id)
            .await
            .unwrap();
        assert!(anchor_gone);
        assert!(fallback.iter().any(|post| post.id == later.id));
        assert!(!fallback.iter().any(|post| post.id == root.id));
        let _: Value = fixture_request(
            &http,
            &base,
            &token_a,
            Method::DELETE,
            &format!("channels/{public_id}/members/{}", b.me().id),
            None,
        )
        .await;
        // Public post details can remain readable after leaving. The
        // refreshed search list must still enforce the joined-room policy.
        assert!(b.refresh_search_results(&parked).await.unwrap().is_empty());
        assert!(
            matches!(
                b.refresh_anchored_timeline(public_id, &root.id).await,
                Err(Error::Http(StatusCode::FORBIDDEN | StatusCode::NOT_FOUND))
            ),
            "Fall back only for a still-joined room, even if public REST history is readable"
        );
    })
    .catch_unwind()
    .await;
    if check.is_err() {
        for id in owned_posts {
            let _ = a.set_post_saved(&id, false).await;
            let _ = b.set_post_saved(&id, false).await;
        }
    }
    for channel in [private_id, public_id] {
        let _: Value = fixture_request(
            &http,
            &base,
            &token_a,
            Method::DELETE,
            &format!("channels/{channel}"),
            None,
        )
        .await;
    }
    if let Err(failure) = check {
        std::panic::resume_unwind(failure);
    }
}

#[tokio::test]
#[ignore = "requires two ordinary accounts on the disposable loopback fixture"]
async fn recent_mentions_find_reply_and_open_original_without_broadcast_matches() {
    let env = |name: &str| std::env::var(name).unwrap();
    let base = Url::parse(&env("MM_TEST_URL")).unwrap();
    assert!(matches!(
        base.host_str(),
        Some("127.0.0.1" | "[::1]" | "localhost")
    ));
    let a = Client::resume(base.as_str(), &env("MM_TEST_TOKEN_A"))
        .await
        .unwrap();
    let b = Client::resume(base.as_str(), &env("MM_TEST_TOKEN_B"))
        .await
        .unwrap();
    assert_ne!(a.me().id, b.me().id);
    let channel = env("MM_TEST_CHANNEL");
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = b
        .send(
            &channel,
            None,
            &format!("Synthetic root {nonce}"),
            &format!("mention-root-{nonce}"),
        )
        .await
        .unwrap();
    let reply = b
        .send(
            &channel,
            Some(&root.id),
            &format!("@{} synthetic reply {nonce}", a.me().username),
            &format!("mention-reply-{nonce}"),
        )
        .await
        .unwrap();
    let broadcast = b
        .send(
            &channel,
            None,
            &format!("@channel synthetic broadcast {nonce}"),
            &format!("mention-broadcast-{nonce}"),
        )
        .await
        .unwrap();

    let page = a.recent_mentions(0).await.unwrap();
    assert!(page.posts.iter().any(|post| post.id == reply.id));
    assert!(
        !page
            .posts
            .iter()
            .any(|post| post.id == root.id || post.id == broadcast.id)
    );
    let original = a.open_original(&reply.id).await.unwrap();
    assert_eq!(original.post.id, reply.id);
    assert_eq!(original.post.root_id, root.id);
    assert!(original.thread.iter().any(|post| post.id == reply.id));
}

#[tokio::test]
#[ignore = "requires two ordinary accounts on the disposable loopback fixture"]
async fn mark_unread_from_post_changes_only_the_calling_users_channel_count() {
    let env = |name: &str| std::env::var(name).unwrap();
    let base = Url::parse(&env("MM_TEST_URL")).unwrap();
    assert!(matches!(
        base.host_str(),
        Some("127.0.0.1" | "[::1]" | "localhost")
    ));
    let a = Client::resume(base.as_str(), &env("MM_TEST_TOKEN_A"))
        .await
        .unwrap();
    let b = Client::resume(base.as_str(), &env("MM_TEST_TOKEN_B"))
        .await
        .unwrap();
    assert_ne!(a.me().id, b.me().id);
    let channel = env("MM_TEST_CHANNEL");
    let team = env("MM_TEST_TEAM");
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let target = b
        .send(
            &channel,
            None,
            "Postroom unread fixture",
            &format!("unread-{nonce}"),
        )
        .await
        .unwrap();
    let count = |client: Client| {
        let channel = channel.clone();
        let team = team.clone();
        async move {
            client
                .rooms(&team)
                .await
                .unwrap()
                .iter()
                .find(|row| row.id == channel)
                .unwrap()
                .unread
        }
    };
    a.mark_read(&channel).await.unwrap();
    b.mark_read(&channel).await.unwrap();
    assert_eq!(count(a.clone()).await, 0);
    assert_eq!(count(b.clone()).await, 0);
    a.mark_channel_unread_from(&target.id).await.unwrap();
    assert!(
        count(a.clone()).await > 0,
        "the caller's sidebar count must be nonzero"
    );
    assert_eq!(count(b).await, 0, "other participants must stay read");
    a.mark_read(&channel).await.unwrap();
    assert_eq!(
        count(a).await,
        0,
        "a new deliberate read may clear the marker"
    );
}

#[tokio::test]
#[ignore = "requires two ordinary accounts on the disposable loopback fixture"]
async fn followed_thread_is_personal_across_two_channels_and_preserves_reply_context() {
    let env = |name: &str| std::env::var(name).unwrap();
    let base = Url::parse(&env("MM_TEST_URL")).unwrap();
    assert!(matches!(
        base.host_str(),
        Some("127.0.0.1" | "[::1]" | "localhost")
    ));
    let token_a = env("MM_TEST_TOKEN_A");
    let token_b = env("MM_TEST_TOKEN_B");
    let a = Client::resume(base.as_str(), &token_a).await.unwrap();
    let b = Client::resume(base.as_str(), &token_b).await.unwrap();
    assert_ne!(a.me().id, b.me().id);
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(redirect::Policy::none())
        .build()
        .unwrap();
    let team = env("MM_TEST_TEAM");
    let first = env("MM_TEST_CHANNEL");
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let second: Value = fixture_request(&http, &base, &token_a, Method::POST, "channels", Some(json!({
        "name": format!("postroom-followed-{nonce}"), "display_name": "Postroom followed threads",
        "team_id": team, "type": "O",
    }))).await;
    let second = second["id"].as_str().unwrap();
    let _: Value = fixture_request(
        &http,
        &base,
        &token_a,
        Method::POST,
        &format!("channels/{second}/members"),
        Some(json!({"user_id": b.me().id})),
    )
    .await;
    let first_root = b
        .send(
            &first,
            None,
            "Other fixture thread",
            &format!("other-{nonce}"),
        )
        .await
        .unwrap();
    let root = b
        .send(
            second,
            None,
            "Followed fixture thread",
            &format!("followed-{nonce}"),
        )
        .await
        .unwrap();
    b.send(
        second,
        Some(&root.id),
        "First reply materializes the thread",
        &format!("followed-existing-{nonce}"),
    )
    .await
    .unwrap();
    assert!(!a.is_following_thread(&team, &root.id).await.unwrap());
    a.set_thread_following(&team, &root.id, true).await.unwrap();
    assert!(a.is_following_thread(&team, &root.id).await.unwrap());
    let reply = b
        .send(
            second,
            Some(&root.id),
            "A new fixture reply",
            &format!("followed-reply-{nonce}"),
        )
        .await
        .unwrap();
    let page = a.followed_threads(&team, None).await.unwrap();
    assert!(
        !page
            .threads
            .iter()
            .any(|thread| thread.root.id == first_root.id)
    );
    let followed = page
        .threads
        .iter()
        .find(|thread| thread.root.id == root.id)
        .unwrap();
    assert_eq!(followed.root.channel_id, second);
    assert!(followed.unread_replies >= 1);
    let displayed_cutoff = followed.last_reply_at;
    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    let later_reply = b
        .send(
            second,
            Some(&root.id),
            "Later fixture reply",
            &format!("followed-later-{nonce}"),
        )
        .await
        .unwrap();
    assert!(later_reply.created_at > displayed_cutoff as i64);
    let marked = a
        .mark_followed_thread_read_through(&team, &root.id, displayed_cutoff)
        .await
        .unwrap();
    assert_eq!(
        marked.unread_replies, 1,
        "a reply newer than the confirmed inbox row stays unread"
    );
    let updated = a.followed_threads(&team, None).await.unwrap();
    let newest = updated
        .threads
        .iter()
        .find(|thread| thread.root.id == root.id)
        .unwrap();
    assert_eq!(newest.unread_replies, 1);
    let marked_all = a
        .mark_followed_thread_read_through(&team, &root.id, newest.last_reply_at)
        .await
        .unwrap();
    assert_eq!(marked_all.unread_replies, 0);
    let stale_click = a
        .mark_followed_thread_read_through(&team, &root.id, displayed_cutoff)
        .await
        .unwrap();
    assert_eq!(
        stale_click.unread_replies, 0,
        "don't roll back a confirmed newer read"
    );

    let b_following = b.is_following_thread(&team, &root.id).await.unwrap();
    let original = a.open_followed_original(&root.id).await.unwrap();
    assert_eq!(original.post.id, root.id);
    assert!(original.thread.iter().any(|post| post.id == reply.id));
    a.set_thread_following(&team, &root.id, false)
        .await
        .unwrap();
    assert!(!a.is_following_thread(&team, &root.id).await.unwrap());
    assert!(
        !a.followed_threads(&team, None)
            .await
            .unwrap()
            .threads
            .iter()
            .any(|row| row.root.id == root.id)
    );
    assert_eq!(
        b.is_following_thread(&team, &root.id).await.unwrap(),
        b_following
    );
}

#[tokio::test]
#[ignore = "requires disposable two-account Mattermost fixture"]
async fn direct_notification_consent_mute_and_activation_are_scoped() {
    use mm_client::{LiveEvent, NotificationEvent, NotificationInbox};
    use std::time::Duration;
    use tokio::sync::mpsc::Receiver;
    use uuid::Uuid;

    async fn next_direct(events: &mut Receiver<LiveEvent>) -> NotificationEvent {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if let LiveEvent::Notification(event) = events.recv().await.unwrap() {
                    return event;
                }
            }
        })
        .await
        .expect("live direct post")
    }

    let var = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("Missing {name}"));
    let base = Url::parse(&var("MM_TEST_URL")).unwrap();
    assert!(matches!(
        base.host_str(),
        Some("127.0.0.1" | "[::1]" | "localhost")
    ));
    assert!(base.path() == "/" && base.username().is_empty() && base.password().is_none());
    let (ta, tb) = (var("MM_TEST_TOKEN_A"), var("MM_TEST_TOKEN_B"));
    let a = Client::resume(base.as_str(), &ta).await.unwrap();
    let b = Client::resume(base.as_str(), &tb).await.unwrap();
    assert_ne!(a.me().id, b.me().id);
    let http = reqwest::Client::builder()
        .redirect(redirect::Policy::none())
        .no_proxy()
        .build()
        .unwrap();
    let dm: Value = fixture_request(
        &http,
        &base,
        &ta,
        Method::POST,
        "channels/direct",
        Some(json!([a.me().id, b.me().id])),
    )
    .await;
    let room = dm["id"].as_str().unwrap();
    let member = format!("channels/{room}/members/{}", b.me().id);
    let original: Value = fixture_request(&http, &base, &tb, Method::GET, &member, None).await;
    let settings = format!("{member}/notify_props");
    let update = |desktop, mark_unread| {
        fixture_request::<Value>(
            &http,
            &base,
            &tb,
            Method::PUT,
            &settings,
            Some(json!({"desktop": desktop, "mark_unread": mark_unread})),
        )
    };
    let status_path = format!("users/{}/status", b.me().id);
    let original_status: Value =
        fixture_request(&http, &base, &tb, Method::GET, &status_path, None).await;
    let update_status = |status| {
        fixture_request::<Value>(
            &http,
            &base,
            &tb,
            Method::PUT,
            &status_path,
            Some(json!({"user_id": b.me().id, "status": status})),
        )
    };
    let mut posts = Vec::new();
    let check = std::panic::AssertUnwindSafe(async {
        update("default", "all").await;
        let mut events = b.subscribe();
        loop {
            if tokio::time::timeout(Duration::from_secs(15), events.recv())
                .await
                .unwrap()
                == Some(LiveEvent::Connected)
            {
                break;
            }
        }
        let test_time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let send = |actor: Client, kind: &str| {
            let text = format!("Notification fixture {test_time} {kind}");
            async move {
                actor
                    .send(room, None, &text, &Uuid::new_v4().simple().to_string())
                    .await
                    .unwrap()
            }
        };
        let mut inbox = NotificationInbox::new(&b);
        posts.push((false, send(a.clone(), "before consent").await.id));
        let before = next_direct(&mut events).await;
        assert!(
            inbox
                .prepare(&b, &before, None, false)
                .await
                .unwrap()
                .is_none()
        );
        inbox.set_enabled(true);
        assert!(
            inbox
                .prepare(&b, &before, None, false)
                .await
                .unwrap()
                .is_none()
        );
        posts.push((true, send(b.clone(), "own").await.id));
        let own = next_direct(&mut events).await;
        assert!(
            inbox
                .prepare(&b, &own, None, false)
                .await
                .unwrap()
                .is_none()
        );
        posts.push((false, send(a.clone(), "focused").await.id));
        let focused = next_direct(&mut events).await;
        assert!(
            inbox
                .prepare(&b, &focused, Some(room), false)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            inbox
                .prepare(&b, &focused, None, false)
                .await
                .unwrap()
                .is_none()
        );
        update("default", "mention").await;
        posts.push((false, send(a.clone(), "muted").await.id));
        let muted = next_direct(&mut events).await;
        assert!(
            inbox
                .prepare(&b, &muted, None, false)
                .await
                .unwrap()
                .is_none()
        );
        update("none", "all").await;
        posts.push((false, send(a.clone(), "channel desktop disabled").await.id));
        let desktop_none = next_direct(&mut events).await;
        assert!(
            inbox
                .prepare(&b, &desktop_none, None, false)
                .await
                .unwrap()
                .is_none()
        );
        update("default", "all").await;
        update_status("dnd").await;
        posts.push((false, send(a.clone(), "DND").await.id));
        let dnd = next_direct(&mut events).await;
        assert!(
            inbox
                .prepare(&b, &dnd, None, false)
                .await
                .unwrap()
                .is_none()
        );
        update_status("online").await;
        b.mark_read(room).await.unwrap();
        let read_badge = b.notification_badge().await.unwrap();
        let delivered = send(a.clone(), "allowed").await;
        posts.push((false, delivered.id.clone()));
        let event = next_direct(&mut events).await;
        assert_eq!(event.room(), room);
        let opaque = inbox
            .prepare(&b, &event, None, false)
            .await
            .unwrap()
            .expect("notification")
            .key;
        assert!(
            inbox
                .prepare(&b, &event, None, false)
                .await
                .unwrap()
                .is_none()
        );
        assert!(inbox.open(&a, opaque).await.unwrap().is_none());
        assert!(inbox.open(&b, Uuid::new_v4()).await.unwrap().is_none());
        assert!(
            NotificationInbox::new(&b)
                .open(&b, opaque)
                .await
                .unwrap()
                .is_none()
        );
        let target = inbox.open(&b, opaque).await.unwrap().unwrap();
        assert_eq!(target.post.id, delivered.id);
        assert_eq!(target.post.channel_id, room);
        assert!(inbox.open(&b, opaque).await.unwrap().is_none());
        assert!(b.notification_badge().await.unwrap() > read_badge);
        b.mark_read(room).await.unwrap();
        assert_eq!(b.notification_badge().await.unwrap(), read_badge);
        posts.push((false, send(a.clone(), "withdraw consent").await.id));
        let later = next_direct(&mut events).await;
        let pending = inbox
            .prepare(&b, &later, None, false)
            .await
            .unwrap()
            .unwrap()
            .key;
        inbox.set_enabled(false);
        inbox.set_enabled(true);
        assert!(inbox.open(&b, pending).await.unwrap().is_none());
    })
    .catch_unwind()
    .await;
    let _: Value = fixture_request(
        &http,
        &base,
        &tb,
        Method::PUT,
        &settings,
        Some(original["notify_props"].clone()),
    )
    .await;
    update_status(original_status["status"].as_str().unwrap()).await;
    for (from_b, post) in posts {
        let token = if from_b { &tb } else { &ta };
        let _: Value = fixture_request(
            &http,
            &base,
            token,
            Method::DELETE,
            &format!("posts/{post}"),
            None,
        )
        .await;
    }
    if let Err(failure) = check {
        std::panic::resume_unwind(failure);
    }
}

#[tokio::test]
#[ignore = "requires a disposable loopback Mattermost instance"]
async fn edits_deletes_and_pins_converge_for_two_members() {
    let env = |key: &str| std::env::var(key).unwrap_or_else(|_| panic!("Missing {key}"));
    let base = Url::parse(&env("MM_TEST_URL")).expect("fixture URL");
    assert!(matches!(
        base.host_str(),
        Some("127.0.0.1" | "[::1]" | "localhost")
    ));
    assert!(base.path() == "/" && base.username().is_empty() && base.password().is_none());
    let token_a = env("MM_TEST_TOKEN_A");
    let a = Client::resume(base.as_str(), &token_a).await.unwrap();
    let b = Client::resume(base.as_str(), &env("MM_TEST_TOKEN_B"))
        .await
        .unwrap();
    let http = reqwest::Client::builder()
        .redirect(redirect::Policy::none())
        .no_proxy()
        .build()
        .unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let room: Value = fixture_request(
        &http,
        &base,
        &token_a,
        Method::POST,
        "channels",
        Some(json!({
            "name": format!("postroom-mutations-{nonce}"),
            "display_name": "Postroom message mutations",
            "team_id": env("MM_TEST_TEAM"),
            "type": "P",
        })),
    )
    .await;
    let room = room["id"].as_str().unwrap();
    let _: Value = fixture_request(
        &http,
        &base,
        &token_a,
        Method::POST,
        &format!("channels/{room}/members"),
        Some(json!({"user_id": b.me().id})),
    )
    .await;

    let root = a
        .send(room, None, "Mutation test root", &format!("root-{nonce}"))
        .await
        .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("original.txt");
    std::fs::write(&path, "Synthetic attachment").unwrap();
    let attached = a.upload_file(room, &path).await.unwrap();
    let reply = a
        .send_with_files(
            room,
            Some(&root.id),
            "Original reply text",
            &format!("reply-{nonce}"),
            std::slice::from_ref(&attached.id),
        )
        .await
        .unwrap();
    a.verify_edit_target(room, &reply.id).await.unwrap();
    assert_eq!(
        b.verify_edit_target(room, &reply.id)
            .await
            .unwrap_err()
            .status(),
        Some(403)
    );
    assert_eq!(
        a.verify_edit_target(&env("MM_TEST_CHANNEL"), &reply.id)
            .await
            .unwrap_err()
            .status(),
        Some(404)
    );
    assert_eq!(
        a.edit_post(
            &env("MM_TEST_CHANNEL"),
            &reply.id,
            &reply.body,
            "Wrong channel"
        )
        .await
        .unwrap_err()
        .status(),
        Some(404)
    );
    let peer_post = b
        .send(room, None, "Peer edit target", &format!("peer-{nonce}"))
        .await
        .unwrap();
    b.verify_edit_target(room, &peer_post.id).await.unwrap();
    let denial = b
        .edit_post(room, &reply.id, &reply.body, "Peer cannot edit")
        .await
        .unwrap_err();
    assert_eq!(denial.status(), Some(403));
    assert_eq!(
        b.delete_post(room, &reply.id).await.unwrap_err().status(),
        Some(403)
    );
    assert_eq!(
        a.set_post_pinned(&env("MM_TEST_CHANNEL"), &reply.id, true)
            .await
            .unwrap_err()
            .status(),
        Some(404)
    );

    let mut events = a.subscribe();
    let changed = |mut events: tokio::sync::mpsc::Receiver<mm_client::LiveEvent>| async move {
        tokio::time::timeout(std::time::Duration::from_secs(8), async {
            loop {
                if matches!(
                    events.recv().await.expect("live event"),
                    mm_client::LiveEvent::PostChanged(Some(channel)) if channel == room
                ) {
                    break;
                }
            }
        })
        .await
        .expect("post change event");
        events
    };
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(8), events.recv())
            .await
            .unwrap(),
        Some(mm_client::LiveEvent::Connected)
    );
    b.set_post_pinned(room, &reply.id, true).await.unwrap();
    let events = changed(events).await;
    let pins = a.pinned_posts(room).await.unwrap();
    assert_eq!(
        pins.iter().map(|post| &post.id).collect::<Vec<_>>(),
        [&reply.id]
    );
    assert!(pins[0].pinned);
    let original = b.open_original(&reply.id).await.unwrap();
    assert_eq!(original.post.id, reply.id);
    assert_eq!(original.post.root_id, root.id);
    assert!(original.thread.iter().any(|post| post.id == reply.id));
    b.set_post_saved(&reply.id, true).await.unwrap();

    let updated = a
        .edit_post(room, &reply.id, &reply.body, "Edited **reply**")
        .await
        .unwrap();
    let events = changed(events).await;
    assert_eq!(updated.root_id, root.id);
    assert_eq!(updated.pending_id, reply.pending_id);
    assert_eq!(updated.files[0].id, attached.id);
    assert!(updated.pinned && updated.edited_at > 0);
    assert_eq!(b.pinned_posts(room).await.unwrap()[0].body, updated.body);
    assert!(
        b.saved_posts(0)
            .await
            .unwrap()
            .posts
            .iter()
            .any(|post| post.id == reply.id && post.body == updated.body)
    );
    assert!(
        b.thread(&root.id)
            .await
            .unwrap()
            .iter()
            .any(|post| post.id == reply.id && post.body == updated.body)
    );
    assert!(matches!(
        a.edit_post(room, &reply.id, &reply.body, "Overwrites newer text")
            .await,
        Err(Error::InvalidInput(_))
    ));

    b.set_post_pinned(room, &reply.id, false).await.unwrap();
    let events = changed(events).await;
    assert!(a.pinned_posts(room).await.unwrap().is_empty());
    a.delete_post(room, &reply.id).await.unwrap();
    let events = changed(events).await;
    assert!(
        !b.thread(&root.id)
            .await
            .unwrap()
            .iter()
            .any(|post| post.id == reply.id)
    );
    assert!(
        !b.saved_posts(0)
            .await
            .unwrap()
            .posts
            .iter()
            .any(|post| post.id == reply.id)
    );
    assert!(b.open_original(&reply.id).await.is_err());

    a.set_post_pinned(room, &root.id, true).await.unwrap();
    let events = changed(events).await;
    let mut revoked = b.subscribe();
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(8), revoked.recv())
            .await
            .unwrap(),
        Some(mm_client::LiveEvent::Connected)
    );
    let _: Value = fixture_request(
        &http,
        &base,
        &token_a,
        Method::DELETE,
        &format!("channels/{room}/members/{}", b.me().id),
        None,
    )
    .await;
    tokio::time::timeout(std::time::Duration::from_secs(8), async {
        loop {
            if matches!(
                revoked.recv().await.expect("live event"),
                mm_client::LiveEvent::MembershipChanged(Some(channel)) if channel == room
            ) {
                break;
            }
        }
    })
    .await
    .expect("membership revocation event");
    assert!(b.verify_edit_target(room, &peer_post.id).await.is_err());
    assert!(b.pinned_posts(room).await.is_err());
    assert!(b.set_post_pinned(room, &root.id, false).await.is_err());
    a.delete_post(room, &root.id).await.unwrap();
    drop(changed(events).await);
    assert!(a.pinned_posts(room).await.unwrap().is_empty());
    assert!(
        !a.posts(room)
            .await
            .unwrap()
            .iter()
            .any(|post| post.id == root.id)
    );
}

#[tokio::test]
#[ignore = "requires a disposable Mattermost fixture with collapsed threads enabled"]
async fn notification_channel_policy_followed_reply_and_revoked_activation() {
    use mm_client::{LiveEvent, NotificationEvent, NotificationInbox};
    use std::time::Duration;
    use tokio::sync::mpsc::Receiver;
    use uuid::Uuid;

    async fn next_alert(events: &mut Receiver<LiveEvent>, room: &str) -> NotificationEvent {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if let LiveEvent::Notification(event) = events.recv().await.unwrap()
                    && event.room() == room
                {
                    return event;
                }
            }
        })
        .await
        .expect("live post in notification fixture")
    }

    let var = |key: &str| std::env::var(key).unwrap_or_else(|_| panic!("Missing {key}"));
    let base = Url::parse(&var("MM_TEST_URL")).unwrap();
    assert!(matches!(
        base.host_str(),
        Some("127.0.0.1" | "[::1]" | "localhost")
    ));
    assert!(base.path() == "/" && base.username().is_empty() && base.password().is_none());
    let (ta, tb, team) = (
        var("MM_TEST_TOKEN_A"),
        var("MM_TEST_TOKEN_B"),
        var("MM_TEST_TEAM"),
    );
    let a = Client::resume(base.as_str(), &ta).await.unwrap();
    let b = Client::resume(base.as_str(), &tb).await.unwrap();
    assert_ne!(a.me().id, b.me().id);
    let http = reqwest::Client::builder()
        .redirect(redirect::Policy::none())
        .no_proxy()
        .build()
        .unwrap();
    let channel: Value = fixture_request(
        &http, &base, &ta, Method::POST, "channels",
        Some(json!({"name": format!("alerts-{}", Uuid::new_v4().simple()), "display_name": "Synthetic alerts",
            "team_id": team, "type": "P"})),
    ).await;
    let room = channel["id"].as_str().unwrap();
    let members = format!("channels/{room}/members");
    let _: Value = fixture_request(
        &http,
        &base,
        &ta,
        Method::POST,
        &members,
        Some(json!({"user_id": b.me().id})),
    )
    .await;
    let member = format!("{members}/{}", b.me().id);
    let settings = format!("{member}/notify_props");
    let set = |desktop, sound| {
        fixture_request::<Value>(
            &http,
            &base,
            &tb,
            Method::PUT,
            &settings,
            Some(json!({"desktop": desktop, "desktop_sound": sound, "mark_unread": "all"})),
        )
    };
    let user_settings = format!("users/{}/patch", b.me().id);
    let profile: Value = fixture_request(&http, &base, &tb, Method::GET, "users/me", None).await;
    let original_props = profile["notify_props"].clone();
    let mut keyword_props = original_props.clone();
    let keyword = format!("alertkeyword{}", Uuid::new_v4().simple());
    let previous_keys = original_props["mention_keys"].as_str().unwrap_or_default();
    keyword_props["mention_keys"] = json!(format!("{previous_keys},{keyword}"));
    let update_user_settings = |props| {
        fixture_request::<Value>(
            &http,
            &base,
            &tb,
            Method::PUT,
            &user_settings,
            Some(json!({"notify_props": props})),
        )
    };
    let mut events = b.subscribe();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(15), events.recv())
            .await
            .unwrap(),
        Some(LiveEvent::Connected)
    );
    let mut inbox = NotificationInbox::new(&b);
    inbox.set_enabled(true);

    let send = |root: Option<String>, message: String| {
        let sender = a.clone();
        async move {
            sender
                .send(
                    room,
                    root.as_deref(),
                    &message,
                    &Uuid::new_v4().simple().to_string(),
                )
                .await
                .unwrap()
        }
    };
    let check = std::panic::AssertUnwindSafe(async {
        set("mention", "off").await;
        b.mark_read(room).await.unwrap();
        let start_badge = b.notification_badge().await.unwrap();
        let root = send(None, "Synthetic root".into()).await;
        let event = next_alert(&mut events, room).await;
        assert!(
            inbox
                .prepare(&b, &event, None, false)
                .await
                .unwrap()
                .is_none()
        );
        let count_after_root = b.notification_badge().await.unwrap();
        send(None, format!("@{} test mention", b.me().username)).await;
        let event = next_alert(&mut events, room).await;
        let alert = inbox
            .prepare(&b, &event, None, false)
            .await
            .unwrap()
            .expect("mention");
        assert!(!alert.sound && alert.preview.is_none());
        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                if b.notification_badge().await.unwrap() > start_badge {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "Dock count did not increase from {start_badge} (after root: {count_after_root})"
            )
        });

        update_user_settings(keyword_props).await;
        send(None, format!("Synthetic message with {keyword}")).await;
        let event = next_alert(&mut events, room).await;
        assert!(
            inbox
                .prepare(&b, &event, None, false)
                .await
                .unwrap()
                .is_some()
        );

        // With all activity enabled for the channel, a followed thread emits
        // the server's desktop follower signal and links to the reply.
        set("all", "on").await;
        send(
            Some(root.id.clone()),
            "Synthetic reply before following".into(),
        )
        .await;
        next_alert(&mut events, room).await;
        b.set_thread_following(&team, &root.id, true).await.unwrap();
        let reply = send(Some(root.id.clone()), "Exact synthetic reply".into()).await;
        let event = next_alert(&mut events, room).await;
        assert_eq!(event.root(), Some(root.id.as_str()));
        let alert = inbox
            .prepare(&b, &event, None, true)
            .await
            .unwrap()
            .expect("followed reply");
        assert!(alert.sound);
        assert_eq!(alert.preview.as_deref(), Some("Exact synthetic reply"));
        let original = inbox.open(&b, alert.key).await.unwrap().unwrap();
        assert_eq!(original.post.id, reply.id);
        assert_eq!(original.post.root_id, root.id);

        send(None, "Channel configured for all activity".into()).await;
        let event = next_alert(&mut events, room).await;
        let alert = inbox
            .prepare(&b, &event, None, false)
            .await
            .unwrap()
            .expect("channel activity");
        let _: Value = fixture_request(&http, &base, &ta, Method::DELETE, &member, None).await;
        assert!(matches!(
            inbox.open(&b, alert.key).await,
            Err(Error::Http(StatusCode::FORBIDDEN | StatusCode::NOT_FOUND))
        ));
        assert!(inbox.open(&b, alert.key).await.unwrap().is_none());
    })
    .catch_unwind()
    .await;
    update_user_settings(original_props).await;
    let _: Value = fixture_request(
        &http,
        &base,
        &ta,
        Method::DELETE,
        &format!("channels/{room}"),
        None,
    )
    .await;
    if let Err(failure) = check {
        std::panic::resume_unwind(failure);
    }
}

#[tokio::test]
#[ignore = "requires the disposable loopback Mattermost fixture with two users"]
async fn marking_one_followed_thread_unread_syncs_without_changing_channel_receipt() {
    let env = |name: &str| std::env::var(name).unwrap();
    let base = Url::parse(&env("MM_TEST_URL")).unwrap();
    assert!(matches!(
        base.host_str(),
        Some("127.0.0.1" | "[::1]" | "localhost")
    ));
    assert!(base.path() == "/" && base.username().is_empty() && base.password().is_none());
    // Exercise the ordinary member. The peer owns the temporary channel.
    let token = env("MM_TEST_TOKEN_B");
    let peer_token = env("MM_TEST_TOKEN_A");
    let actor = Client::resume(base.as_str(), &token).await.unwrap();
    let observer = Client::login(
        base.as_str(),
        &env("MM_TEST_USER_B"),
        &env("MM_TEST_PASSWORD_B"),
    )
    .await
    .unwrap();
    let peer = Client::resume(base.as_str(), &peer_token).await.unwrap();
    assert_eq!(actor.me().id, observer.me().id);
    assert_ne!(peer.me().id, observer.me().id);
    let team = env("MM_TEST_TEAM");
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(redirect::Policy::none())
        .build()
        .unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let channel: Value = fixture_request(&http, &base, &peer_token, Method::POST, "channels", Some(json!({
        "name": format!("postroom-thread-unread-{nonce}"), "display_name": "Postroom thread unread",
        "team_id": team, "type": "O"
    }))).await;
    let channel = channel["id"].as_str().unwrap();
    let _: Value = fixture_request(
        &http,
        &base,
        &peer_token,
        Method::POST,
        &format!("channels/{channel}/members"),
        Some(json!({"user_id": actor.me().id})),
    )
    .await;

    let mut roots = Vec::new();
    let mut reply_id = String::new();
    for index in 0..2 {
        let root = peer
            .send(
                channel,
                None,
                "Fixture thread",
                &format!("root-{nonce}-{index}"),
            )
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        peer.send(
            channel,
            Some(&root.id),
            "Fixture reply",
            &format!("reply-{nonce}-{index}"),
        )
        .await
        .unwrap();
        actor
            .set_thread_following(&team, &root.id, true)
            .await
            .unwrap();
        // Keep two replies in the first thread, with a mention at the exact
        // timestamp reached by the read receipt.
        if index == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            let mention = peer
                .send(
                    channel,
                    Some(&root.id),
                    &format!("@{} last reply", actor.me().username),
                    &format!("mentioned-{nonce}"),
                )
                .await
                .unwrap();
            reply_id = mention.id;
        }
        roots.push(root.id);
    }
    let target = &roots[0];
    let neighbor = &roots[1];
    let snapshot = || async {
        let page = observer.followed_threads(&team, None).await.unwrap();
        roots
            .iter()
            .map(|id| {
                let row = page.threads.iter().find(|row| &row.root.id == id).unwrap();
                (row.unread_replies, row.unread_mentions, row.last_reply_at)
            })
            .collect::<Vec<_>>()
    };
    let initial = snapshot().await;
    assert_eq!(initial[0].1, 1, "the last reply mentions the reader");
    for (id, &(_, _, cutoff)) in roots.iter().zip(&initial) {
        let state_path = format!("users/{}/teams/{team}/threads/{id}", actor.me().id);
        let state =
            || fixture_request::<Value>(&http, &base, &token, Method::GET, &state_path, None);
        let prior = state().await["last_viewed_at"].as_u64().unwrap();
        let expected_viewed = cutoff.max(prior);
        if id == target {
            assert!(prior < cutoff);
        }
        let read = actor
            .mark_followed_thread_read_through(&team, id, cutoff)
            .await
            .unwrap();
        assert_eq!(read.unread_replies, 0);
        let confirmed = state().await;
        assert_eq!(confirmed["last_viewed_at"], expected_viewed);
        // Stock 12.0.1 counts replies strictly after the receipt, but mentions
        // at or after it. A server using an exclusive comparison can report zero.
        let remaining = confirmed["unread_mentions"].as_u64().unwrap();
        assert!(remaining == 0 || (id == target && remaining == 1));
        assert_eq!(u64::from(read.unread_mentions), remaining);
        let repeated = actor
            .mark_followed_thread_read_through(&team, id, cutoff)
            .await
            .unwrap();
        assert_eq!(repeated.unread_replies, 0);
        assert_eq!(repeated.unread_mentions, read.unread_mentions);
        assert_eq!(state().await["last_viewed_at"], expected_viewed);
        let other_session = snapshot().await;
        let expected = if id == target { 0 } else { 1 };
        assert_eq!(
            other_session[expected],
            (0, read.unread_mentions, cutoff),
            "the second session must agree with the receipt including boundary mentions"
        );
    }

    // Move the boundary with an actual later reply, never by adding time
    // to a receipt. This also makes the Mark unread case independent of how
    // the server counts a mention on the boundary.
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let latest = peer
        .send(
            channel,
            Some(target),
            "Confirmed next reply",
            &format!("next-{nonce}"),
        )
        .await
        .unwrap();
    let pending = snapshot().await;
    assert_eq!(pending[0].0, 1);
    assert_eq!(pending[0].2, latest.created_at as u64);
    let stale = actor
        .mark_followed_thread_read_through(&team, target, initial[0].2)
        .await
        .unwrap();
    assert_eq!(stale.unread_replies, 1);
    let confirmed = actor
        .mark_followed_thread_read_through(&team, target, pending[0].2)
        .await
        .unwrap();
    assert_eq!(
        (confirmed.unread_replies, confirmed.unread_mentions),
        (0, 0)
    );

    actor.mark_read(channel).await.unwrap();
    let member_path = format!("channels/{channel}/members/{}", actor.me().id);
    let receipt =
        || fixture_request::<Value>(&http, &base, &token, Method::GET, &member_path, None);
    let before = receipt().await;
    let before_threads = snapshot().await;
    assert_eq!(before_threads[0].0, 0);
    assert_eq!(before_threads[1].0, 0);
    assert!(
        actor
            .mark_followed_thread_unread(&team, &reply_id)
            .await
            .is_err()
    );
    let marked = actor
        .mark_followed_thread_unread(&team, target)
        .await
        .unwrap();
    assert_eq!(marked.unread_replies, 3);
    let after = snapshot().await;
    assert_eq!((after[0].0, after[0].1), (3, 1));
    assert_eq!(
        after[1], before_threads[1],
        "the neighboring root stays read"
    );
    let after_channel = receipt().await;
    for field in [
        "last_viewed_at",
        "msg_count",
        "msg_count_root",
        "mention_count",
    ] {
        assert_eq!(
            after_channel[field], before[field],
            "channel receipt field {field}"
        );
    }

    actor
        .set_thread_following(&team, neighbor, false)
        .await
        .unwrap();
    assert!(
        actor
            .mark_followed_thread_unread(&team, neighbor)
            .await
            .is_err()
    );
    let _: Value = fixture_request(
        &http,
        &base,
        &peer_token,
        Method::DELETE,
        &member_path,
        None,
    )
    .await;
    assert!(
        actor
            .mark_followed_thread_unread(&team, target)
            .await
            .is_err()
    );
}
