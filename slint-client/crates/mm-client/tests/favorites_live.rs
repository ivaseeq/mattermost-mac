// Run only against the disposable stock fixture.
use mm_client::{ChannelVisibility, Client, LiveEvent, SidebarCategoryChange};
use serde_json::Value;
use std::time::Duration;
use uuid::Uuid;

fn fixture(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("Missing {name}"))
}

#[tokio::test]
#[ignore = "requires a disposable loopback Mattermost fixture with two teams"]
async fn favorites_live_two_sessions() {
    let site = fixture("MM_TEST_URL");
    let url = url::Url::parse(&site).unwrap();
    assert_eq!(url.host_str(), Some("127.0.0.1"));
    assert!(url.path() == "/" && url.username().is_empty() && url.password().is_none());
    let admin = Client::resume(&site, &fixture("MM_TEST_TOKEN_A"))
        .await
        .unwrap();
    let user = Client::resume(&site, &fixture("MM_TEST_TOKEN_B"))
        .await
        .unwrap();
    let second = Client::login(
        &site,
        &fixture("MM_TEST_USER_B"),
        &fixture("MM_TEST_PASSWORD_B"),
    )
    .await
    .unwrap();
    assert_eq!(user.me(), second.me());
    assert_ne!(fixture("MM_TEST_TOKEN_B"), second.token());
    let team = fixture("MM_TEST_TEAM");
    let sibling = fixture("MM_TEST_TEAM_OTHER");
    let prefix = Uuid::new_v4().simple().to_string();
    let room = admin
        .create_channel(
            &team,
            "Favorite test",
            &format!("fav-{prefix}"),
            ChannelVisibility::Private,
        )
        .await
        .unwrap();
    let anchor = admin
        .create_channel(
            &team,
            "Order test",
            &format!("order-{prefix}"),
            ChannelVisibility::Private,
        )
        .await
        .unwrap();
    for id in [&room.id, &anchor.id] {
        admin.add_channel_member(id, &user.me().id).await.unwrap();
    }

    let categories = format!(
        "{site}/api/v4/users/{}/teams/{team}/channels/categories",
        user.me().id
    );
    let http = reqwest::Client::new();
    let read = || async {
        http.get(&categories)
            .bearer_auth(second.token())
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    };

    second.favorite_channels(&team).await.unwrap();
    let custom = http
        .post(&categories)
        .bearer_auth(second.token())
        .json(&serde_json::json!({
            "team_id": team,
            "user_id": user.me().id,
            "display_name": "My channels",
            "sorting": "manual",
            "channel_ids": [room.id],
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    second
        .set_channel_favorite(&team, &anchor.id, true)
        .await
        .unwrap();
    let before = read().await;
    let other_before = user.favorite_channels(&sibling).await.unwrap();

    let mut events = second.subscribe();
    tokio::time::timeout(Duration::from_secs(12), async {
        while events.recv().await.unwrap() != LiveEvent::Connected {}
    })
    .await
    .unwrap();

    assert!(
        user.set_channel_favorite(&sibling, &room.id, true)
            .await
            .is_err()
    );
    assert_eq!(
        user.set_channel_favorite(&team, &room.id, true)
            .await
            .unwrap()[..2],
        [room.id.clone(), anchor.id.clone()]
    );
    tokio::time::timeout(Duration::from_secs(12), async {
        while events.recv().await.unwrap() != LiveEvent::FavoritesChanged(None) {}
    })
    .await
    .unwrap();

    let added = read().await;
    let favorite_ids = |snapshot: &Value| {
        snapshot["categories"]
            .as_array()
            .unwrap()
            .iter()
            .find(|category| category["type"] == "favorites")
            .unwrap()["channel_ids"]
            .clone()
    };
    assert_eq!(favorite_ids(&added)[0], room.id);
    assert_eq!(favorite_ids(&added)[1], anchor.id);
    assert_eq!(before["order"], added["order"]);
    let custom_snapshot = |snapshot: &Value| {
        snapshot["categories"]
            .as_array()
            .unwrap()
            .iter()
            .find(|category| category["id"] == custom["id"])
            .unwrap()
            .clone()
    };
    assert_eq!(
        custom_snapshot(&before)["channel_ids"],
        serde_json::json!([room.id])
    );
    assert_eq!(custom_snapshot(&before), custom_snapshot(&added));
    // Stock keeps the original personal category placement as well as
    // the favorite preference. Exercise our own API against that real shape.
    let initial = user.sidebar_categories(&team).await.unwrap();
    let placements = |catalog: &mm_client::SidebarCategories| {
        catalog
            .categories()
            .iter()
            .filter(|row| row.channel_ids.contains(&room.id))
            .map(|row| (row.id.clone(), row.channel_ids.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(placements(&initial).len(), 2);
    let created = user
        .change_sidebar_categories(
            &initial,
            SidebarCategoryChange::Create {
                name: "Side project".into(),
            },
        )
        .await
        .unwrap();
    let third = created.created_id.unwrap();
    let remote = second.sidebar_categories(&team).await.unwrap();
    let renamed = second
        .change_sidebar_categories(
            &remote,
            SidebarCategoryChange::Rename {
                id: third.clone(),
                name: "Another project".into(),
            },
        )
        .await
        .unwrap();
    assert_eq!(placements(&renamed.catalog), placements(&initial));
    let stale = user
        .change_sidebar_categories(
            &created.catalog,
            SidebarCategoryChange::Rename {
                id: third.clone(),
                name: "Would overwrite".into(),
            },
        )
        .await;
    assert!(matches!(
        stale,
        Err(mm_client::SidebarCategoryError::Conflict)
    ));
    let removed = second
        .change_sidebar_categories(
            &renamed.catalog,
            SidebarCategoryChange::Delete { id: third },
        )
        .await
        .unwrap();
    assert_eq!(placements(&removed.catalog), placements(&initial));
    assert_eq!(
        removed
            .catalog
            .categories()
            .iter()
            .map(|row| &row.id)
            .collect::<Vec<_>>(),
        initial
            .categories()
            .iter()
            .map(|row| &row.id)
            .collect::<Vec<_>>()
    );
    assert_eq!(
        user.favorite_channels(&sibling).await.unwrap(),
        other_before
    );

    assert!(
        !admin
            .favorite_channels(&team)
            .await
            .unwrap()
            .contains(&room.id)
    );

    // Creating and deleting the third category can leave gaps in the
    // server's numeric sort_order. Check every other field and the complete
    // order. Unfavoriting must preserve even the new numeric positions.
    let after_category_changes = read().await;
    let with_current_positions = |mut snapshot: Value| {
        for category in snapshot["categories"].as_array_mut().unwrap() {
            let current = after_category_changes["categories"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["id"] == category["id"])
                .unwrap();
            category["sort_order"] = current["sort_order"].clone();
        }
        snapshot
    };
    assert_eq!(after_category_changes, with_current_positions(added));
    second
        .set_channel_favorite(&team, &room.id, false)
        .await
        .unwrap();
    assert_eq!(read().await, with_current_positions(before));
    assert!(
        !user
            .favorite_channels(&team)
            .await
            .unwrap()
            .contains(&room.id)
    );
    admin
        .remove_channel_member(&room.id, &user.me().id)
        .await
        .unwrap();
    assert!(
        user.set_channel_favorite(&team, &room.id, true)
            .await
            .is_err()
    );
    assert!(
        !user
            .favorite_channels(&team)
            .await
            .unwrap()
            .contains(&room.id)
    );
}
