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
    assert_eq!(first.author, a.me().username);
    assert_eq!(
        a.recover_send(&channel, &marker).await.unwrap().unwrap().id,
        first.id
    );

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
    wait_for_event(&mut events, LiveEvent::ThreadChanged(first.id.clone())).await;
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
}
