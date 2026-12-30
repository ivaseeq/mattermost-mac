use super::*;
use crate::presence::tests::{Exchange, fixture, me, ok};
use serde_json::json;
use std::time::Duration;

fn config(flag: &str) -> Exchange {
    ok(
        "GET /api/v4/config/client",
        json!({"EnableCustomUserStatuses":flag}),
    )
}

fn profile(id: &str, status: &str) -> Exchange {
    ok(
        "GET /api/v4/users/me",
        json!({"id":id,"props":{"customStatus":status}}),
    )
}

fn status(text: &str) -> CustomStatus {
    CustomStatus {
        emoji: "calendar".into(),
        text: text.into(),
        duration: "one_hour".into(),
        expires_at: Some("2099-05-05T14:05:06Z".into()),
    }
}

fn record(status: &CustomStatus) -> Exchange {
    profile("self", &serde_json::to_string(status).unwrap())
}

#[tokio::test]
async fn custom_status_put_and_delete_are_self_only_and_read_back_independently() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let desired = status("Встреча");
        let (client, fixture) = fixture(vec![
            me("self"),
            config("true"),
            profile("self", ""),
            config("true"),
            profile("self", ""),
            (
                "PUT /api/v4/users/me/status/custom",
                Some(json!({
                    "emoji":"calendar","text":"Встреча","duration":"one_hour",
                    "expires_at":"2099-05-05T14:05:06Z"
                })),
                "200 OK",
                json!({"status":"OK"}),
            ),
            config("true"),
            record(&desired),
            config("true"),
            record(&desired),
            (
                "DELETE /api/v4/users/me/status/custom",
                None,
                "200 OK",
                json!({"status":"OK"}),
            ),
            config("true"),
            profile("self", ""),
        ])
        .await;
        let before = client.self_custom_status().await.unwrap();
        let result = client
            .update_self_custom_status(&before, Some(&desired), || true)
            .await
            .unwrap();
        let CustomStatusUpdate::Readback(saved) = result else {
            panic!("expected independent readback")
        };
        assert_eq!(saved.current, Some(desired));
        assert_eq!(
            client
                .update_self_custom_status(&saved, None, || true)
                .await
                .unwrap(),
            CustomStatusUpdate::Readback(CustomStatusSnapshot {
                enabled: true,
                current: None
            })
        );
        fixture.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn custom_status_preflight_blocks_disabled_mismatched_and_superseded_writes() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let existing = status("Сохранить");
        let replaced = status("Второй сеанс");
        for (flag, current) in [
            ("false", record(&existing)),
            ("true", record(&replaced)),
            ("true", profile("other", "")),
        ] {
            let (client, fixture) = fixture(vec![
                me("self"),
                config("true"),
                record(&existing),
                config(flag),
                current,
            ])
            .await;
            let before = client.self_custom_status().await.unwrap();
            let outcome = client
                .update_self_custom_status(&before, None, || panic!("must not reach write gate"))
                .await;
            assert!(matches!(
                outcome,
                Ok(CustomStatusUpdate::ChangedBeforeWrite(_)) | Err(Error::InvalidResponse)
            ));
            fixture.await.unwrap();
        }
        let (client, fixture) = fixture(vec![
            me("self"),
            config("true"),
            record(&existing),
            config("true"),
            record(&existing),
        ])
        .await;
        let before = client.self_custom_status().await.unwrap();
        assert!(matches!(
            client
                .update_self_custom_status(&before, None, || false)
                .await,
            Err(Error::InvalidInput(_))
        ));
        fixture.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn denied_custom_status_is_not_confirmed_and_invalid_text_never_writes() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let existing = status("Сохранить");
        let (client, fixture) = fixture(vec![
            me("self"),
            config("true"),
            record(&existing),
            config("true"),
            record(&existing),
            (
                "DELETE /api/v4/users/me/status/custom",
                None,
                "403 Forbidden",
                json!({}),
            ),
        ])
        .await;
        let before = client.self_custom_status().await.unwrap();
        assert!(matches!(
            client
                .update_self_custom_status(&before, Some(&status(&"я".repeat(101))), || true)
                .await,
            Err(Error::InvalidInput(_))
        ));
        assert_eq!(
            client
                .update_self_custom_status(&before, None, || true)
                .await
                .unwrap_err()
                .status(),
            Some(403)
        );
        fixture.await.unwrap();
    })
    .await
    .unwrap();
}

#[test]
fn permanent_custom_status_omits_expiry_and_live_is_scoped_to_the_self_profile() {
    let no_expiry = CustomStatus {
        emoji: String::new(),
        text: "я".repeat(100),
        duration: String::new(),
        expires_at: None,
    };
    assert!(no_expiry.valid_update());
    assert!(
        serde_json::to_value(&no_expiry)
            .unwrap()
            .get("expires_at")
            .is_none()
    );
    let raw = json!({
        "id":"self","props":{"customStatus":json!({
            "emoji":"","text":"я".repeat(100),"duration":"","expires_at":NO_EXPIRY
        }).to_string()}
    });
    assert_eq!(
        serde_json::from_value::<Profile>(raw)
            .unwrap()
            .verify("self")
            .unwrap(),
        Some(no_expiry)
    );
    assert!(is_self_custom_status_event(
        &json!({"event":"user_updated","data":{"user":{"id":"self"}}}),
        "self"
    ));
    assert!(!is_self_custom_status_event(
        &json!({"event":"user_updated","data":{"user":{"id":"someone"}}}),
        "self"
    ));
}
