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

fn validate_post_id(post: &str) -> Result<()> {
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
