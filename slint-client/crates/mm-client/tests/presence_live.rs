//! Only run by the disposable, loopback-only Mattermost contract suite.
use mm_client::{Client, CustomStatus, CustomStatusUpdate, LiveEvent, Presence, PresenceUpdate};
use std::time::Duration;
use tokio::time::timeout;

fn fixture(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("Missing {name}"))
}

#[tokio::test]
#[ignore = "requires two sessions for a disposable loopback Mattermost account"]
async fn availability_and_custom_status_round_trip_independently_between_sessions() {
    let site = fixture("MM_TEST_URL");
    let url = url::Url::parse(&site).unwrap();
    assert_eq!(url.host_str(), Some("127.0.0.1"));
    assert!(url.path() == "/" && url.username().is_empty() && url.password().is_none());
    let viewer = Client::resume(&site, &fixture("MM_TEST_TOKEN_B"))
        .await
        .unwrap();
    let writer = Client::login(
        &site,
        &fixture("MM_TEST_USER_B"),
        &fixture("MM_TEST_PASSWORD_B"),
    )
    .await
    .unwrap();
    assert_eq!(viewer.me().id, fixture("MM_TEST_USER_ID_B"));
    assert_eq!(writer.me().id, viewer.me().id);
    assert!(writer.token() != viewer.token());
    let mut events = viewer.subscribe();
    timeout(Duration::from_secs(12), async {
        while events.recv().await.unwrap() != LiveEvent::Connected {}
    })
    .await
    .unwrap();
    let initial = writer.self_presence().await.unwrap();
    let empty = viewer.self_custom_status().await.unwrap();
    assert!(initial.editable() && empty.enabled && empty.current.is_none());
    let mut presence = viewer.self_presence_changes();
    let mut statuses = viewer.self_custom_status_changes();
    let choice = if initial.status == Presence::DoNotDisturb {
        Presence::Away
    } else {
        Presence::DoNotDisturb
    };
    let update = writer.update_self_presence(initial, choice, || true).await;
    let outcome = match &update {
        Ok(PresenceUpdate::ChangedBeforeWrite(_)) => "ChangedBeforeWrite",
        Ok(PresenceUpdate::Invalidated) => "Invalidated",
        Ok(PresenceUpdate::Readback(_)) => "Readback",
        Err(_) => "RequestError",
    };
    eprintln!("Presence first write outcome: {outcome}");
    let update = update.unwrap();
    assert!(matches!(update, PresenceUpdate::Readback(state) if state.confirms(choice)));
    timeout(Duration::from_secs(10), presence.changed())
        .await
        .unwrap()
        .unwrap();
    let busy = viewer.self_presence().await.unwrap();
    assert!(busy.confirms(choice));
    assert_eq!(viewer.self_custom_status().await.unwrap(), empty);
    // A stale dialog must not overwrite a second device's action.
    assert!(matches!(
        writer.update_self_presence(initial, Presence::Online, || panic!("stale write")).await.unwrap(),
        PresenceUpdate::ChangedBeforeWrite(state) if state == busy
    ));
    let status = CustomStatus {
        text: "Синтетическая проверка • метро".into(),
        emoji: "speech_balloon".into(),
        duration: String::new(),
        expires_at: None,
    };
    let written = writer
        .update_self_custom_status(&empty, Some(&status), || true)
        .await
        .unwrap();
    assert!(
        matches!(written, CustomStatusUpdate::Readback(ref snapshot) if snapshot.current.as_ref() == Some(&status))
    );
    timeout(Duration::from_secs(10), statuses.changed())
        .await
        .unwrap()
        .unwrap();
    let observed = viewer.self_custom_status().await.unwrap();
    assert_eq!(observed.current.as_ref(), Some(&status));
    assert!(viewer.self_presence().await.unwrap().confirms(choice));
    assert!(matches!(
        writer.update_self_custom_status(&empty, None, || panic!("stale clear")).await.unwrap(),
        CustomStatusUpdate::ChangedBeforeWrite(ref current) if current == &observed
    ));
    assert_eq!(
        writer
            .update_self_custom_status(&observed, None, || true)
            .await
            .unwrap(),
        CustomStatusUpdate::Readback(empty.clone())
    );
    assert_eq!(viewer.self_custom_status().await.unwrap(), empty);
    let restored = writer
        .update_self_presence(busy, Presence::Online, || true)
        .await
        .unwrap();
    assert!(
        matches!(restored, PresenceUpdate::Readback(state) if state.confirms(Presence::Online))
    );
    assert!(
        viewer
            .self_presence()
            .await
            .unwrap()
            .confirms(Presence::Online)
    );
    writer.logout_current_login().await.unwrap();
}
