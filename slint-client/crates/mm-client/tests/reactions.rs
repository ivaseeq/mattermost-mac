use std::env;
use std::time::{SystemTime, UNIX_EPOCH};

use mm_client::{Client, ReactionCount};
use url::Url;

fn fixture(name: &str) -> String {
    env::var(name).unwrap_or_else(|_| panic!("Configure fixture variable {name}"))
}

#[tokio::test]
#[ignore = "requires a disposable Mattermost fixture with two ordinary accounts"]
async fn both_accounts_see_counts_and_removal_on_a_thread_reply() {
    let address = fixture("MM_TEST_URL");
    let url = Url::parse(&address).unwrap();
    assert!(matches!(
        url.host_str(),
        Some("127.0.0.1" | "localhost" | "[::1]")
    ));
    let a = Client::resume(&address, &fixture("MM_TEST_TOKEN_A"))
        .await
        .unwrap();
    let b = Client::resume(&address, &fixture("MM_TEST_TOKEN_B"))
        .await
        .unwrap();
    assert_ne!(a.me().id, b.me().id);
    let channel = fixture("MM_TEST_CHANNEL");
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let marker = format!("reaction-fixture-{stamp}");
    let root = a
        .send(&channel, None, "Reaction fixture", &marker)
        .await
        .unwrap();
    let reply = b
        .send(
            &channel,
            Some(&root.id),
            "Reaction fixture reply",
            &format!("{marker}-reply"),
        )
        .await
        .unwrap();

    assert!(a.reactions(&reply.id).await.unwrap().is_empty());
    a.set_reaction(&reply.id, ":heart:", true).await.unwrap();
    assert_eq!(b.reactions(&reply.id).await.unwrap(), [count(1, false)]);
    b.set_reaction(&reply.id, "heart", true).await.unwrap();
    assert_eq!(a.reactions(&reply.id).await.unwrap(), [count(2, true)]);
    assert_eq!(b.reactions(&reply.id).await.unwrap(), [count(2, true)]);
    let thread = b.thread(&root.id).await.unwrap();
    let rendered_reply = thread.iter().find(|post| post.id == reply.id).unwrap();
    assert_eq!(rendered_reply.reactions, [count(2, true)]);
    b.set_reaction(&reply.id, "heart", false).await.unwrap();
    assert_eq!(a.reactions(&reply.id).await.unwrap(), [count(1, true)]);
    assert_eq!(b.reactions(&reply.id).await.unwrap(), [count(1, false)]);
    a.set_reaction(&reply.id, "heart", false).await.unwrap();
    assert!(b.reactions(&reply.id).await.unwrap().is_empty());
    assert!(b.reactions(&root.id).await.unwrap().is_empty());

    assert_eq!(
        b.post_permalink(&reply.id).unwrap(),
        format!(
            "{}/_redirect/pl/{}",
            address.trim_end_matches('/'),
            reply.id
        ),
    );
    assert!(a.post_permalink("../other").is_err());
}

fn count(count: u32, mine: bool) -> ReactionCount {
    ReactionCount {
        emoji: "heart".to_owned(),
        count,
        mine,
    }
}
