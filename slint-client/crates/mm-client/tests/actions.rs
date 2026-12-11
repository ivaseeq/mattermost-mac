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
    use mm_client::{DirectPostEvent, LiveEvent, NotificationInbox};
    use std::time::Duration;
    use tokio::sync::mpsc::Receiver;
    use uuid::Uuid;

    async fn next_direct(events: &mut Receiver<LiveEvent>) -> DirectPostEvent {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if let LiveEvent::DirectPost(event) = events.recv().await.unwrap() {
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
        assert!(inbox.prepare(&b, &before, None).await.unwrap().is_none());
        inbox.set_enabled(true);
        assert!(inbox.prepare(&b, &before, None).await.unwrap().is_none());
        posts.push((true, send(b.clone(), "own").await.id));
        let own = next_direct(&mut events).await;
        assert!(inbox.prepare(&b, &own, None).await.unwrap().is_none());
        posts.push((false, send(a.clone(), "focused").await.id));
        let focused = next_direct(&mut events).await;
        assert!(
            inbox
                .prepare(&b, &focused, Some(room))
                .await
                .unwrap()
                .is_none()
        );
        assert!(inbox.prepare(&b, &focused, None).await.unwrap().is_none());
        update("default", "mention").await;
        posts.push((false, send(a.clone(), "muted").await.id));
        let muted = next_direct(&mut events).await;
        assert!(inbox.prepare(&b, &muted, None).await.unwrap().is_none());
        update("none", "all").await;
        posts.push((false, send(a.clone(), "channel desktop disabled").await.id));
        let desktop_none = next_direct(&mut events).await;
        assert!(
            inbox
                .prepare(&b, &desktop_none, None)
                .await
                .unwrap()
                .is_none()
        );
        update("default", "all").await;
        update_status("dnd").await;
        posts.push((false, send(a.clone(), "DND").await.id));
        let dnd = next_direct(&mut events).await;
        assert!(inbox.prepare(&b, &dnd, None).await.unwrap().is_none());
        update_status("online").await;
        let delivered = send(a.clone(), "allowed").await;
        posts.push((false, delivered.id.clone()));
        let event = next_direct(&mut events).await;
        assert_eq!(event.room(), room);
        let opaque = inbox
            .prepare(&b, &event, None)
            .await
            .unwrap()
            .expect("notification");
        assert!(inbox.prepare(&b, &event, None).await.unwrap().is_none());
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
        posts.push((false, send(a.clone(), "withdraw consent").await.id));
        let later = next_direct(&mut events).await;
        let pending = inbox.prepare(&b, &later, None).await.unwrap().unwrap();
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
