use std::collections::{BTreeMap, HashSet};

use reqwest::Method;
use serde::{Deserialize, Serialize};

use super::{Client, Error, Result, checked};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReactionCount {
    pub emoji: String,
    pub count: u32,
    pub mine: bool,
}

#[derive(Deserialize)]
pub(crate) struct RawReaction {
    user_id: String,
    emoji_name: String,
}

#[derive(Serialize)]
struct NewReaction<'a> {
    user_id: &'a str,
    post_id: &'a str,
    emoji_name: &'a str,
}

impl Client {
    pub async fn reactions(&self, post: &str) -> Result<Vec<ReactionCount>> {
        validate_post_id(post)?;
        let reactions: Option<Vec<RawReaction>> = self.get(&["posts", post, "reactions"]).await?;
        Ok(summarize(reactions.unwrap_or_default(), &self.me().id))
    }

    pub async fn set_reaction(&self, post: &str, emoji: &str, present: bool) -> Result<()> {
        validate_post_id(post)?;
        let emoji = emoji.trim();
        let emoji = emoji
            .strip_prefix(':')
            .and_then(|name| name.strip_suffix(':'))
            .unwrap_or(emoji);
        if !valid_emoji(emoji) {
            return Err(Error::InvalidInput(
                "Enter an emoji name with up to 64 letters, digits, hyphens, underscores or plus signs.",
            ));
        }
        let emoji = emoji.to_ascii_lowercase();
        let user_id = &self.me().id;
        let request = if present {
            self.request(Method::POST, &["reactions"])?
                .json(&NewReaction {
                    user_id,
                    post_id: post,
                    emoji_name: &emoji,
                })
        } else {
            self.request(
                Method::DELETE,
                &["users", user_id, "posts", post, "reactions", &emoji],
            )?
        };
        checked(request.send().await)?;
        Ok(())
    }

    /// Resolve a pasted message link only within the currently signed-in server.
    /// No request is made to the URL supplied by the user.
    pub fn message_id_from_link(&self, input: &str) -> Result<String> {
        message_id_from_link(&self.server, input)
    }

    /// A team-independent message link that also works for direct and group messages.
    pub fn post_permalink(&self, post: &str) -> Result<String> {
        validate_post_id(post)?;
        let mut url = self.server.clone();
        url.path_segments_mut()
            .map_err(|_| Error::Address)?
            .pop_if_empty()
            .extend(["_redirect", "pl", post]);
        Ok(url.into())
    }
}

fn message_id_from_link(server: &url::Url, input: &str) -> Result<String> {
    let invalid = || Error::InvalidInput("Paste a Mattermost message link.");
    let input = input.trim();
    let (scheme, rest) = input.split_once("://").ok_or_else(invalid)?;
    let scheme = if scheme.eq_ignore_ascii_case("mattermost") {
        server.scheme()
    } else if scheme.eq_ignore_ascii_case("https") {
        "https"
    } else if scheme.eq_ignore_ascii_case("http") {
        "http"
    } else {
        return Err(invalid());
    };
    // normalize rejects credentials, controls, backslashes and non-loopback HTTP.
    // Reject path normalization tricks before the parser can discard a segment.
    let (_, raw_path) = rest.split_once('/').ok_or_else(invalid)?;
    if raw_path.split('/').any(|part| {
        matches!(
            part.to_ascii_lowercase().replace("%2e", ".").as_str(),
            "." | ".."
        )
    }) || raw_path.contains(['?', '#'])
    {
        return Err(invalid());
    }
    let url = crate::address::normalize(&format!("{scheme}://{rest}")).map_err(|_| invalid())?;
    if url.origin() != server.origin() {
        return Err(Error::InvalidInput(
            "This link belongs to a different Mattermost server.",
        ));
    }
    let prefix = server.path().trim_end_matches('/');
    let suffix = url
        .path()
        .strip_prefix(prefix)
        .and_then(|path| path.strip_prefix('/'))
        .ok_or(Error::InvalidInput(
            "This link is outside the signed-in Mattermost site.",
        ))?;
    let mut segments = suffix.split('/');
    let team = segments.next().ok_or_else(invalid)?;
    let kind = segments.next().ok_or_else(invalid)?;
    let post = segments.next().ok_or_else(invalid)?;
    if team.is_empty()
        || !team
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        || kind != "pl"
        || segments.next().is_some()
        || !raw_path.trim_end_matches('/').ends_with(post)
    {
        return Err(invalid());
    }
    validate_post_id(post)?;
    Ok(post.to_owned())
}

#[cfg(test)]
mod permalink_tests {
    use super::*;

    #[test]
    fn message_link_keeps_site_and_origin_and_accepts_native_formats() {
        let server = crate::address::normalize("https://chat.example/mm").unwrap();
        let post = "abcdefghijklmnopqrstuvwxyz";
        for url in [
            format!("https://CHAT.example:443/mm/team-1/pl/{post}"),
            format!("mattermost://chat.example/mm/team-1/pl/{post}"),
            format!("https://chat.example/mm/_redirect/pl/{post}"),
        ] {
            assert_eq!(message_id_from_link(&server, &url).unwrap(), post);
        }
        for url in [
            format!("https://chat.example.evil/mm/team/pl/{post}"),
            format!("https://chat.example:444/mm/team/pl/{post}"),
            format!("https://chat.example/mm-alt/team/pl/{post}"),
            format!("https://chat.example/team/pl/{post}"),
            format!("https://chat.example/mm/%2e%2e/mm/team/pl/{post}"),
            format!("https://chat.example/mm/team/pl/{post}?next=evil"),
            format!("https://chat.example/mm/channels/{post}"),
            format!("https://chat.example/mm/team/pl/{post}/api/v4"),
            format!("https://someone@chat.example/mm/team/pl/{post}"),
            format!("file://chat.example/mm/team/pl/{post}"),
        ] {
            assert!(message_id_from_link(&server, &url).is_err(), "{url}");
        }
    }
}

pub(crate) fn summarize(reactions: Vec<RawReaction>, current_user: &str) -> Vec<ReactionCount> {
    let mut users_by_emoji = BTreeMap::<String, HashSet<String>>::new();
    for reaction in reactions {
        if valid_emoji(&reaction.emoji_name) && !reaction.user_id.is_empty() {
            users_by_emoji
                .entry(reaction.emoji_name.to_ascii_lowercase())
                .or_default()
                .insert(reaction.user_id);
        }
    }
    users_by_emoji
        .into_iter()
        .map(|(emoji, users)| ReactionCount {
            emoji,
            count: users.len().try_into().unwrap_or(u32::MAX),
            mine: users.contains(current_user),
        })
        .collect()
}

fn valid_emoji(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_+".contains(&byte))
}

pub(crate) fn validate_post_id(post: &str) -> Result<()> {
    if post.len() == 26
        && post
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
    {
        Ok(())
    } else {
        Err(Error::InvalidInput(
            "Invalid Mattermost message identifier.",
        ))
    }
}
