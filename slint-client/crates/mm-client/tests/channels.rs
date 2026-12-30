// Run against a fresh loopback Mattermost fixture with two teams and three synthetic accounts.
use mm_client::{ChannelVisibility, Client, Error, Room};
use url::Url;
use uuid::Uuid;

fn fixture(key: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| panic!("Missing {key}"))
}

fn denied(error: Error) -> bool {
    matches!(error.status(), Some(403 | 404))
}

fn assert_single_search_hit(rooms: &[Room], mut created: Room) {
    let [hit] = rooms else {
        panic!("expected one public channel from the selected team");
    };
    // A server-generated post can advance activity between creation and
    // search. Keep the exact comparison for identity and all other fields.
    assert!(hit.last_post_at >= created.last_post_at);
    created.last_post_at = hit.last_post_at;
    assert_eq!(hit, &created);
}

#[tokio::test]
#[ignore = "requires a fresh loopback Mattermost fixture, MM_TEST_TEAM_OTHER and MM_TEST_TOKEN_C"]
async fn channel_directory_membership_and_conversations() {
    let base = Url::parse(&fixture("MM_TEST_URL")).expect("fixture URL");
    assert!(matches!(
        base.host_str(),
        Some("127.0.0.1" | "[::1]" | "localhost")
    ));
    assert!(base.path() == "/" && base.username().is_empty() && base.password().is_none());
    let a = Client::resume(base.as_str(), &fixture("MM_TEST_TOKEN_A"))
        .await
        .unwrap();
    let b = Client::resume(base.as_str(), &fixture("MM_TEST_TOKEN_B"))
        .await
        .unwrap();
    let c = Client::resume(base.as_str(), &fixture("MM_TEST_TOKEN_C"))
        .await
        .unwrap();
    let team = fixture("MM_TEST_TEAM");
    let other = fixture("MM_TEST_TEAM_OTHER");
    assert_ne!(team, other);
    assert_ne!(a.me().id, b.me().id);
    assert_ne!(b.me().id, c.me().id);

    let term = format!("postroomdir{}", Uuid::new_v4().simple());
    let private_name = format!("{term}-private");
    let public = a
        .create_channel(&team, "Directory check", &term, ChannelVisibility::Public)
        .await
        .unwrap();
    let private = a
        .create_channel(
            &team,
            "Private directory check",
            &private_name,
            ChannelVisibility::Private,
        )
        .await
        .unwrap();
    let sibling = a
        .create_channel(&other, "Directory check", &term, ChannelVisibility::Public)
        .await
        .unwrap();
    let listed = b.public_channels(&team, "", 0).await.unwrap();
    assert!(listed.rooms.iter().any(|room| room.id == public.id));
    assert!(
        !listed
            .rooms
            .iter()
            .any(|room| room.id == private.id || room.id == sibling.id)
    );
    let searched = b.public_channels(&team, &term, 0).await.unwrap();
    assert_single_search_hit(&searched.rooms, public.clone());
    let other_search = a.public_channels(&other, &term, 0).await.unwrap();
    assert_single_search_hit(&other_search.rooms, sibling);

    let refused = b
        .add_channel_member(&private.id, &b.me().id)
        .await
        .unwrap_err();
    assert!(denied(refused));
    assert!(denied(
        b.channel_roster(&private.id, "", 0).await.unwrap_err()
    ));
    b.add_channel_member(&public.id, &b.me().id).await.unwrap();
    assert!(
        b.rooms(&team)
            .await
            .unwrap()
            .iter()
            .any(|room| room.id == public.id)
    );
    assert!(
        !b.rooms(&other)
            .await
            .unwrap()
            .iter()
            .any(|room| room.id == public.id)
    );
    let public_roster = a.channel_roster(&public.id, "", 0).await.unwrap();
    assert!(
        public_roster
            .members
            .iter()
            .any(|entry| entry.user == *b.me())
    );
    b.remove_channel_member(&public.id, &b.me().id)
        .await
        .unwrap();
    assert!(
        !b.rooms(&team)
            .await
            .unwrap()
            .iter()
            .any(|room| room.id == public.id)
    );

    let candidates = a
        .search_people(&b.me().username, Some(&team), Some(&private.id))
        .await
        .unwrap();
    assert_eq!(candidates, [b.me().clone()]);
    a.add_channel_member(&private.id, &b.me().id).await.unwrap();
    assert!(
        b.rooms(&team)
            .await
            .unwrap()
            .iter()
            .any(|room| room.id == private.id)
    );
    assert!(
        a.search_people(&b.me().username, Some(&team), Some(&private.id))
            .await
            .unwrap()
            .is_empty()
    );
    let ordinary = b
        .channel_member_permissions(&team, &private.id)
        .await
        .unwrap();
    assert!(!ordinary.manage_roles);
    let channel_admin = a
        .channel_member_permissions(&team, &private.id)
        .await
        .unwrap();
    assert!(channel_admin.manage_roles && channel_admin.manage_members);
    assert!(
        b.channel_member_permissions(&other, &private.id)
            .await
            .is_err()
    );
    let refusal = b
        .set_channel_admin(&private.id, &a.me().id, false)
        .await
        .unwrap_err();
    assert!(denied(refusal));
    for admin in [true, false] {
        a.set_channel_admin(&private.id, &b.me().id, admin)
            .await
            .unwrap();
        let page = a
            .channel_roster(&private.id, &b.me().username, 0)
            .await
            .unwrap();
        assert_eq!(page.members.len(), 1);
        assert_eq!(page.members[0].user, *b.me());
        assert_eq!(page.members[0].admin, admin);
        let permissions = b
            .channel_member_permissions(&team, &private.id)
            .await
            .unwrap();
        assert_eq!(permissions.manage_roles, admin);
        if admin {
            assert!(permissions.manage_members);
        }
    }
    let team_role_url = base
        .join(&format!("api/v4/teams/{team}/members/{}/roles", b.me().id))
        .unwrap();
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    for (team_roles, can_manage_roles) in [("team_user team_admin", true), ("team_user", false)] {
        http.put(team_role_url.clone())
            .bearer_auth(a.token())
            .json(&serde_json::json!({ "roles": team_roles }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();

        let permissions = b
            .channel_member_permissions(&team, &private.id)
            .await
            .unwrap();
        assert_eq!(permissions.manage_roles, can_manage_roles);
    }
    a.remove_channel_member(&private.id, &b.me().id)
        .await
        .unwrap();
    assert!(denied(
        b.channel_roster(&private.id, "", 0).await.unwrap_err()
    ));

    let people = a.search_people(&c.me().username, None, None).await.unwrap();
    assert_eq!(people, [c.me().clone()]);
    assert!(a.create_conversation(&[a.me().id.clone()]).await.is_err());
    let direct = a.create_conversation(&[b.me().id.clone()]).await.unwrap();
    let dm_from_peer = b.create_conversation(&[a.me().id.clone()]).await.unwrap();
    assert_eq!(direct.id, dm_from_peer.id);
    assert_eq!(direct.name, format!("@{}", b.me().username));
    let group = a
        .create_conversation(&[b.me().id.clone(), c.me().id.clone()])
        .await
        .unwrap();
    let group_from_peer = c
        .create_conversation(&[b.me().id.clone(), a.me().id.clone()])
        .await
        .unwrap();
    assert_eq!(group.id, group_from_peer.id);
    assert_ne!(group.id, direct.id);
    assert!(
        c.rooms(&team)
            .await
            .unwrap()
            .iter()
            .any(|room| room.id == group.id)
    );
    let roster = c.channel_roster(&group.id, "", 0).await.unwrap();
    assert_eq!(roster.members.len(), 3);
}

#[tokio::test]
#[ignore = "requires disposable loopback Mattermost accounts"]
async fn channel_mute_round_trips_only_the_viewers_mark_unread() {
    let base = Url::parse(&fixture("MM_TEST_URL")).unwrap();
    assert!(matches!(
        base.host_str(),
        Some("127.0.0.1" | "[::1]" | "localhost")
    ));
    assert!(base.path() == "/" && base.username().is_empty() && base.password().is_none());
    let team = fixture("MM_TEST_TEAM");
    let channel = fixture("MM_TEST_CHANNEL");
    let token = fixture("MM_TEST_TOKEN_B");
    let client = Client::resume(base.as_str(), &token).await.unwrap();
    let peer = Client::resume(base.as_str(), &fixture("MM_TEST_TOKEN_A"))
        .await
        .unwrap();
    assert_ne!(client.me().id, peer.me().id);
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let member_url = base
        .join(&format!(
            "api/v4/channels/{channel}/members/{}",
            client.me().id
        ))
        .unwrap();
    let props = || async {
        let member: serde_json::Value = http
            .get(member_url.clone())
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(member["user_id"], client.me().id);
        assert_eq!(member["channel_id"], channel);
        member["notify_props"].clone()
    };
    let before = props().await;
    let other = peer.channel_info(&team, &channel).await.unwrap().unwrap().4;
    let initial = client
        .channel_info(&team, &channel)
        .await
        .unwrap()
        .unwrap()
        .4
        .unwrap();
    assert_eq!(
        before["mark_unread"],
        if initial { "mention" } else { "all" }
    );
    for muted in [!initial, initial] {
        assert_eq!(
            client.set_channel_muted(&channel, muted).await.unwrap(),
            Some(muted)
        );
        let mut expected = before.clone();
        expected["mark_unread"] = (if muted { "mention" } else { "all" }).into();
        assert_eq!(props().await, expected);
        assert_eq!(
            client
                .channel_info(&team, &channel)
                .await
                .unwrap()
                .unwrap()
                .4,
            Some(muted)
        );
        assert_eq!(
            peer.channel_info(&team, &channel).await.unwrap().unwrap().4,
            other
        );
    }
}
