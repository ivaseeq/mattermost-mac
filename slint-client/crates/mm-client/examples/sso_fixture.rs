//! Disposable loopback probe. The fixture pipes only its own synthetic grant via stdin.
use mm_client::{Client, Error, LiveEvent};
use std::{io, time::Duration};

#[derive(serde::Deserialize)]
struct Grant {
    port: u16,
    user_id: String,
    access_token: String,
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let Ok(grant) = serde_json::from_reader::<_, Grant>(io::stdin().lock()) else {
        panic!("Expected a synthetic grant from the SSO fixture");
    };
    assert!(grant.port >= 1024);
    let site = format!("http://127.0.0.1:{}", grant.port);
    let client = Client::resume(&site, &grant.access_token)
        .await
        .expect("OAuth session rejected");
    assert!(client.me().id == grant.user_id);
    assert!(!client.is_login_session());
    client.teams().await.expect("Teams request failed");
    let mut events = client.subscribe();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(15), events.recv()).await,
        Ok(Some(LiveEvent::Connected))
    ));
    assert!(matches!(
        client.logout_current_login().await,
        Err(Error::InvalidInput(_))
    ));
    println!(
        "session: mm-client resumed, read teams, connected WebSocket and rejected password-session logout"
    );
}
