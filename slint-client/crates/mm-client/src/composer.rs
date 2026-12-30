use crate::{Client, RawChannel, Result, body, checked};
use reqwest::Method;
use serde::{Deserialize, Deserializer};
use std::collections::HashSet;

const LIMIT: usize = 6;

pub struct CompletionName {
    pub name: String,
    pub detail: String,
}

#[derive(Deserialize)]
struct User {
    username: String,
    #[serde(default)]
    first_name: String,
    #[serde(default)]
    last_name: String,
    #[serde(default)]
    nickname: String,
    #[serde(default)]
    delete_at: i64,
}

#[derive(Deserialize)]
struct Users {
    #[serde(default, deserialize_with = "list_or_null")]
    users: Vec<User>,
    #[serde(default, deserialize_with = "list_or_null")]
    in_channel: Vec<User>,
    #[serde(default, deserialize_with = "list_or_null")]
    out_of_channel: Vec<User>,
}

fn list_or_null<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    input: D,
) -> std::result::Result<Vec<T>, D::Error> {
    Ok(Option::<Vec<T>>::deserialize(input)?.unwrap_or_default())
}

impl Client {
    pub async fn complete_users(
        &self,
        team: &str,
        channel: &str,
        query: &str,
    ) -> Result<Vec<CompletionName>> {
        // The v4 server reads in_team/in_channel despite the OpenAPI parameter names.
        let response = self
            .request(Method::GET, &["users", "autocomplete"])?
            .query(&[
                ("name", query),
                ("limit", "6"),
                ("in_team", team),
                ("in_channel", channel),
            ])
            .send()
            .await;
        let matches: Users = body(checked(response)?).await?;
        let mut seen = HashSet::new();
        Ok(matches
            .in_channel
            .into_iter()
            .chain(matches.users)
            .chain(matches.out_of_channel)
            .filter(|user| {
                user.delete_at == 0
                    && valid_name(&user.username, ".")
                    && seen.insert(user.username.clone())
            })
            .map(|user| {
                let full_name = format!("{} {}", user.first_name, user.last_name);
                let full_name = full_name.trim();
                CompletionName {
                    name: user.username,
                    detail: if full_name.is_empty() {
                        user.nickname
                    } else {
                        full_name.to_owned()
                    },
                }
            })
            .take(LIMIT)
            .collect())
    }

    pub async fn complete_channels(&self, team: &str, query: &str) -> Result<Vec<CompletionName>> {
        if team.is_empty() {
            return Ok(Vec::new());
        }
        let response = self
            .request(Method::GET, &["teams", team, "channels", "autocomplete"])?
            .query(&[("name", query)])
            .send()
            .await;
        let channels: Vec<RawChannel> = body(checked(response)?).await?;
        Ok(channels
            .into_iter()
            .filter(|channel| {
                channel.team_id == team
                    && channel.delete_at == 0
                    && matches!(channel.kind.as_str(), "O" | "P")
                    && valid_name(&channel.name, "")
            })
            .map(|channel| CompletionName {
                name: channel.name,
                detail: channel.display_name,
            })
            .take(LIMIT)
            .collect())
    }

    pub async fn complete_custom_emoji(&self, query: &str) -> Result<Vec<String>> {
        #[derive(Deserialize)]
        struct Emoji {
            name: String,
        }
        let response = self
            .request(Method::GET, &["emoji", "autocomplete"])?
            .query(&[("name", query)])
            .send()
            .await;
        let emoji: Option<Vec<Emoji>> = body(checked(response)?).await?;
        Ok(emoji
            .unwrap_or_default()
            .into_iter()
            .map(|emoji| emoji.name)
            .filter(|name| valid_name(name, "+"))
            .take(LIMIT)
            .collect())
    }
}

fn valid_name(name: &str, extra: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "-_".contains(ch) || extra.contains(ch))
}
