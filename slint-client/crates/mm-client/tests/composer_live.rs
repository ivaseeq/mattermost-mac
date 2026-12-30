use mm_client::Client;
use std::{env, io::Cursor};
use url::Url;

fn fixture(name: &str) -> String {
    env::var(name).unwrap_or_else(|_| panic!("Configure fixture variable {name}"))
}

#[tokio::test]
#[ignore = "requires disposable loopback Mattermost with custom emoji enabled"]
async fn composer_autocomplete_from_mattermost() {
    let site = fixture("MM_TEST_URL");
    let url = Url::parse(&site).unwrap();
    assert!(matches!(
        url.host_str(),
        Some("127.0.0.1" | "localhost" | "[::1]")
    ));
    let token = fixture("MM_TEST_TOKEN_A");
    let team = fixture("MM_TEST_TEAM");
    let channel = fixture("MM_TEST_CHANNEL");
    let peer = fixture("MM_TEST_USER_B");
    let client = Client::resume(&site, &token).await.unwrap();

    let users = client.complete_users(&team, &channel, &peer).await.unwrap();
    assert!(users.iter().any(|choice| choice.name == peer));
    let channels = client.complete_channels(&team, "town").await.unwrap();
    assert!(channels.iter().any(|choice| choice.name == "town-square"));

    let mut png = Cursor::new(Vec::new());
    image::DynamicImage::new_rgba8(2, 2)
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    let name = format!(
        "composer-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let form = reqwest::multipart::Form::new()
        .text(
            "emoji",
            serde_json::json!({"name": name, "creator_id": client.me().id}).to_string(),
        )
        .part(
            "image",
            reqwest::multipart::Part::bytes(png.into_inner())
                .file_name("composer.png")
                .mime_str("image/png")
                .unwrap(),
        );
    let response = reqwest::Client::new()
        .post(format!("{site}/api/v4/emoji"))
        .bearer_auth(&token)
        .multipart(form)
        .send()
        .await
        .unwrap();
    assert!(
        response.status().is_success(),
        "Emoji fixture creation returned {}",
        response.status()
    );
    assert_eq!(client.complete_custom_emoji(&name).await.unwrap(), [name]);
}
