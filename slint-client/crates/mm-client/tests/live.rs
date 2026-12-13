use mm_client::{Client, LiveEvent};
use std::{env, time::Duration};
use url::Url;

fn variable(name: &str) -> String {
    env::var(name).unwrap_or_else(|_| panic!("Configure fixture variable {name}"))
}

async fn wait_for_event(events: &mut tokio::sync::mpsc::Receiver<LiveEvent>, expected: LiveEvent) {
    let result = tokio::time::timeout(Duration::from_secs(20), async {
        while let Some(event) = events.recv().await {
            if event == expected {
                return true;
            }
        }
        false
    })
    .await;
    assert_eq!(result, Ok(true), "Missing expected event {expected:?}");
}

#[tokio::test]
#[ignore = "requires a disposable two-account Mattermost fixture"]
async fn two_accounts_read_send_reply_and_receive_invalidations() {
    let address = variable("MM_TEST_URL");
    let url = Url::parse(&address).unwrap();
    assert!(matches!(
        url.host_str(),
        Some("127.0.0.1" | "localhost" | "[::1]")
    ));
    let a = Client::login(
        &address,
        &variable("MM_TEST_USER_A"),
        &variable("MM_TEST_PASSWORD_A"),
    )
    .await
    .unwrap();
    let b = Client::resume(&address, &variable("MM_TEST_TOKEN_B"))
        .await
        .unwrap();
    let a_pat = Client::login(&address, "", &variable("MM_TEST_TOKEN_A"))
        .await
        .unwrap();
    assert_eq!(a.me(), a_pat.me());
    assert_ne!(a.me().id, b.me().id);

    let team = variable("MM_TEST_TEAM");
    let channel = variable("MM_TEST_CHANNEL");
    assert!(a.teams().await.unwrap().iter().any(|row| row.id == team));
    assert!(
        b.rooms(&team)
            .await
            .unwrap()
            .iter()
            .any(|row| row.id == channel)
    );
    b.mark_read(&channel).await.unwrap();
    let mut events = b.subscribe();
    wait_for_event(&mut events, LiveEvent::Connected).await;
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let marker = format!("postroom-{timestamp}");
    let first = a.send(&channel, None, &marker, &marker).await.unwrap();
    wait_for_event(&mut events, LiveEvent::ChannelChanged(channel.clone())).await;
    wait_for_event(&mut events, LiveEvent::ThreadChanged(first.id.clone())).await;
    assert_eq!(first.author, a.me().username);
    assert_eq!(first.pending_id, marker);
    let recovered = a.recover_send(&channel, &marker).await.unwrap().unwrap();
    assert_eq!(recovered.id, first.id);
    assert_eq!(recovered.pending_id, marker);

    let posts = b.posts(&channel).await.unwrap();
    assert!(
        posts
            .iter()
            .any(|post| post.id == first.id && post.author == a.me().username)
    );
    assert!(
        posts
            .windows(2)
            .all(|rows| rows[0].created_at <= rows[1].created_at)
    );
    let room = b
        .rooms(&team)
        .await
        .unwrap()
        .into_iter()
        .find(|room| room.id == channel)
        .unwrap();
    assert!(room.unread > 0);
    b.mark_read(&channel).await.unwrap();
    let room = b
        .rooms(&team)
        .await
        .unwrap()
        .into_iter()
        .find(|room| room.id == channel)
        .unwrap();
    assert_eq!(room.unread, 0);

    let reply_id = marker + "-reply";
    let reply = a
        .send(&channel, Some(&first.id), &reply_id, &reply_id)
        .await
        .unwrap();
    wait_for_event(&mut events, LiveEvent::ChannelChanged(channel.clone())).await;
    wait_for_event(&mut events, LiveEvent::ThreadChanged(first.id.clone())).await;
    let room = b
        .rooms(&team)
        .await
        .unwrap()
        .into_iter()
        .find(|room| room.id == channel)
        .unwrap();
    assert_eq!(
        room.unread, 0,
        "A reply alone leaves the channel badge clear"
    );
    let thread = b.thread(&first.id).await.unwrap();
    assert!(thread.iter().any(|post| post.id == first.id));
    assert!(
        thread
            .iter()
            .any(|post| post.id == reply.id && post.root_id == first.id)
    );
    assert!(
        thread
            .windows(2)
            .all(|rows| rows[0].created_at <= rows[1].created_at)
    );

    let posts = b.posts(&channel).await.unwrap();
    let root = posts.iter().find(|post| post.id == first.id).unwrap();
    assert!(
        root.reply_count > 0,
        "The timeline should show that the root has a reply"
    );

    a.set_reaction(&first.id, "+1", true).await.unwrap();
    wait_for_event(&mut events, LiveEvent::ChannelChanged(channel.clone())).await;
    let posts = b.posts(&channel).await.unwrap();
    let reacted = posts.iter().find(|post| post.id == first.id).unwrap();
    assert!(
        reacted
            .reactions
            .iter()
            .any(|reaction| reaction.emoji == "+1" && reaction.count == 1 && !reaction.mine)
    );
    a.set_reaction(&reply.id, "tada", true).await.unwrap();
    wait_for_event(&mut events, LiveEvent::ChannelChanged(channel.clone())).await;
    let thread = a.thread(&first.id).await.unwrap();
    let reacted_reply = thread.iter().find(|post| post.id == reply.id).unwrap();
    assert!(
        reacted_reply
            .reactions
            .iter()
            .any(|reaction| reaction.emoji == "tada" && reaction.mine)
    );

    a.set_reaction(&first.id, "+1", false).await.unwrap();
    wait_for_event(&mut events, LiveEvent::ChannelChanged(channel.clone())).await;
    assert!(b.reactions(&first.id).await.unwrap().is_empty());
}

#[tokio::test]
#[ignore = "requires an explicitly seeded 132-message disposable channel"]
async fn older_cursor_pages_are_exclusive_and_bounded() {
    let address = variable("MM_TEST_URL");
    let url = Url::parse(&address).unwrap();
    assert!(matches!(
        url.host_str(),
        Some("127.0.0.1" | "localhost" | "[::1]")
    ));
    let channel = variable("MM_TEST_OLDER_CHANNEL");
    let client = Client::resume(&address, &variable("MM_TEST_TOKEN_A"))
        .await
        .unwrap();
    let latest = client.posts(&channel).await.unwrap();
    assert_eq!(latest.len(), 60);
    let earlier = client
        .older_posts(&channel, &latest[0].id, 60)
        .await
        .unwrap();
    assert_eq!(earlier.len(), 60);
    let oldest = client
        .older_posts(&channel, &earlier[0].id, 60)
        .await
        .unwrap();
    assert!(!oldest.is_empty() && oldest.len() < 60);
    let combined: Vec<_> = oldest.iter().chain(&earlier).chain(&latest).collect();
    let unique: std::collections::HashSet<_> = combined.iter().map(|post| &post.id).collect();
    assert_eq!(unique.len(), combined.len());
    assert_eq!(
        combined
            .iter()
            .filter(|post| post.body.starts_with("PERF COAST "))
            .count(),
        132
    );
    let bounded = client.history_window(&channel, 180).await.unwrap();
    assert_eq!(
        combined.iter().map(|post| &post.id).collect::<Vec<_>>(),
        bounded.iter().map(|post| &post.id).collect::<Vec<_>>()
    );
}
