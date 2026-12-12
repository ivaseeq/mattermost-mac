use futures_util::{StreamExt, TryStreamExt, stream};
use std::collections::HashSet;

use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize};

use super::{
    ChannelMember, Client, Error, Post, PostList, RawChannel, RawPost, Result, body, checked,
};

const PAGE_SIZE: usize = 40;
const CONTEXT_SIZE: &str = "30";
const FLAGGED_POST: &str = "flagged_post";

#[derive(Deserialize)]
struct MentionProfile {
    id: String,
    username: String,
    #[serde(default)]
    first_name: String,
    #[serde(default)]
    notify_props: std::collections::HashMap<String, String>,
}

impl MentionProfile {
    fn search_terms(&self) -> String {
        let direct = format!("@{}", self.username);
        let mut seen = HashSet::new();
        self.notify_props
            .get("mention_keys")
            .into_iter()
            .flat_map(|keys| keys.split(','))
            .chain(
                self.notify_props
                    .get("first_name")
                    .filter(|value| *value == "true")
                    .map(|_| self.first_name.as_str()),
            )
            .chain(std::iter::once(direct.as_str()))
            .map(str::trim)
            // Quote literal keys; omit malformed keys rather than translating
            // them into Mattermost search syntax. Exclude broadcast mentions.
            .filter(|key| {
                !key.is_empty()
                    && !key.contains(['"', '\\'])
                    && !key.chars().any(char::is_control)
                    && !matches!(
                        key.to_ascii_lowercase().as_str(),
                        "@all" | "@here" | "@channel"
                    )
                    && seen.insert(key.to_lowercase())
            })
            .map(|key| format!("\"{key}\""))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

#[derive(Debug)]
pub struct ActionPage {
    pub posts: Vec<Post>,
    pub has_more: bool,
}

/// A freshly authorized navigation snapshot for a result that may be outside
/// the current conversation or the loaded history.
#[derive(Debug)]
pub struct OpenOriginal {
    pub post: Post,
    pub team_id: String,
    pub timeline: Vec<Post>,
    pub thread: Vec<Post>,
}

#[derive(Serialize)]
struct SavedPreference<'a> {
    user_id: &'a str,
    category: &'a str,
    name: &'a str,
    value: &'a str,
}

#[derive(Deserialize)]
struct SavedEntry {
    user_id: String,
    category: String,
    name: String,
    value: String,
}

impl Client {
    pub async fn search_posts(&self, terms: &str, page: u32) -> Result<ActionPage> {
        let terms = terms.trim();
        if terms.is_empty() {
            return Err(Error::InvalidInput("Enter a message search."));
        }
        self.search_post_page(terms, page, false).await
    }

    pub async fn recent_mentions(&self, page: u32) -> Result<ActionPage> {
        let profile: MentionProfile = self.get(&["users", "me"]).await?;
        if profile.id != self.me().id || profile.username != self.me().username {
            return Err(Error::InvalidResponse);
        }
        let terms = profile.search_terms();
        if terms.is_empty() {
            return Err(Error::InvalidResponse);
        }
        self.search_post_page(&terms, page, true).await
    }

    async fn search_post_page(&self, terms: &str, page: u32, any: bool) -> Result<ActionPage> {
        let response = checked(
            self.request(Method::POST, &["posts", "search"])?
                .json(&serde_json::json!({
                    "terms": terms,
                    "page": page,
                    "per_page": PAGE_SIZE,
                    "is_or_search": any,
                    "include_deleted_channels": false,
                }))
                .send()
                .await,
        )?;
        self.action_page(body(response).await?).await
    }

    pub async fn saved_posts(&self, page: u32) -> Result<ActionPage> {
        let response = checked(
            self.request(Method::GET, &["users", "me", "posts", "flagged"])?
                .query(&[("page", page as usize), ("per_page", PAGE_SIZE)])
                .send()
                .await,
        )?;
        self.action_page(body(response).await?).await
    }

    pub async fn saved_post_ids(&self) -> Result<HashSet<String>> {
        let response: Vec<SavedEntry> = match self
            .get(&["users", "me", "preferences", FLAGGED_POST])
            .await
        {
            Ok(entries) => entries,
            Err(Error::Http(StatusCode::NOT_FOUND)) => return Ok(HashSet::new()),
            Err(error) => return Err(error),
        };
        Ok(response
            .into_iter()
            .filter(|entry| {
                entry.user_id == self.me().id
                    && entry.category == FLAGGED_POST
                    && entry.value == "true"
            })
            .map(|entry| entry.name)
            .collect())
    }

    pub async fn set_post_saved(&self, id: &str, saved: bool) -> Result<()> {
        super::address::endpoint(&self.server, &[id])?;
        if saved {
            let post = self.original_post(id).await?;
            self.require_membership(&post.channel_id).await?;
        }
        let entry = [SavedPreference {
            user_id: &self.me().id,
            category: FLAGGED_POST,
            name: id,
            value: "true",
        }];
        let endpoint = ["users", "me", "preferences", "delete"];
        let (method, path) = if saved {
            (Method::PUT, &endpoint[..3])
        } else {
            (Method::POST, &endpoint[..])
        };
        checked(self.request(method, path)?.json(&entry).send().await)?;
        Ok(())
    }

    /// Drop an unavailable message anchor without treating its status as
    /// proof of lost room access. Fallback data is returned only after an
    /// independent joined-room check, including for readable public rooms.
    pub async fn refresh_anchored_timeline(
        &self,
        room: &str,
        anchor: &str,
    ) -> Result<(Vec<Post>, bool)> {
        match self.open_original(anchor).await {
            Ok(context) if context.post.channel_id == room => Ok((context.timeline, false)),
            Ok(_) => Err(Error::InvalidResponse),
            Err(Error::Http(StatusCode::FORBIDDEN | StatusCode::NOT_FOUND)) => {
                let posts = self.posts(room).await?;
                self.require_membership(room).await?;
                Ok((posts, true))
            }
            Err(error) => Err(error),
        }
    }

    pub async fn open_original(&self, id: &str) -> Result<OpenOriginal> {
        self.open_post_context(id, false).await
    }

    pub async fn open_followed_original(&self, root: &str) -> Result<OpenOriginal> {
        self.open_post_context(root, true).await
    }

    async fn open_post_context(&self, id: &str, include_thread: bool) -> Result<OpenOriginal> {
        let post = self.post_from_raw(self.original_post(id).await?).await?;
        let channel_id = &post.channel_id;
        let metadata = async {
            let channel: RawChannel = self.get(&["channels", channel_id]).await?;
            if channel.id != *channel_id || channel.delete_at != 0 {
                return Err(Error::Http(StatusCode::NOT_FOUND));
            }
            Ok(channel)
        };
        let anchor_id = if post.root_id.is_empty() {
            &post.id
        } else {
            &post.root_id
        };
        let replies = async {
            if post.root_id.is_empty() && !include_thread {
                Ok(Vec::new())
            } else {
                self.thread(anchor_id).await
            }
        };
        let (channel, mut thread, before, after) = tokio::try_join!(
            metadata,
            replies,
            self.surrounding_posts(channel_id, "before", anchor_id),
            self.surrounding_posts(channel_id, "after", anchor_id),
        )?;
        // The channel list shows joined rooms. Verify membership after fetching
        // context, including for public posts still readable after leaving a room.
        self.require_membership(channel_id).await?;
        thread.retain(|row| row.channel_id == *channel_id);
        let anchor = if post.root_id.is_empty() {
            post.clone()
        } else {
            if !thread
                .iter()
                .any(|row| row.id == post.id && row.channel_id == *channel_id)
            {
                return Err(Error::Http(StatusCode::NOT_FOUND));
            }
            thread
                .iter()
                .find(|row| &row.id == anchor_id && row.channel_id == *channel_id)
                .cloned()
                .ok_or(Error::InvalidResponse)?
        };
        let mut timeline = Vec::with_capacity(before.len() + after.len() + 1);
        let mut ids = HashSet::new();
        for row in std::iter::once(anchor).chain(before).chain(after) {
            if row.channel_id == *channel_id && row.root_id.is_empty() && ids.insert(row.id.clone())
            {
                timeline.push(row);
            }
        }
        timeline.sort_unstable_by(|left, right| {
            (left.created_at, &left.id).cmp(&(right.created_at, &right.id))
        });
        Ok(OpenOriginal {
            post,
            team_id: channel.team_id,
            timeline,
            thread,
        })
    }

    async fn original_post(&self, id: &str) -> Result<RawPost> {
        let post: RawPost = self.get(&["posts", id]).await?;
        if post.id != id || post.delete_at != 0 {
            return Err(Error::Http(StatusCode::NOT_FOUND));
        }
        Ok(post)
    }

    pub(crate) async fn require_membership(&self, channel_id: &str) -> Result<()> {
        let member: ChannelMember = self
            .get(&["channels", channel_id, "members", &self.me().id])
            .await?;
        if member.channel_id != channel_id {
            return Err(Error::InvalidResponse);
        }
        Ok(())
    }

    async fn surrounding_posts(&self, channel: &str, side: &str, id: &str) -> Result<Vec<Post>> {
        let response = checked(
            self.request(Method::GET, &["channels", channel, "posts"])?
                .query(&[
                    (side, id),
                    ("per_page", CONTEXT_SIZE),
                    ("collapsedThreads", "true"),
                ])
                .send()
                .await,
        )?;
        self.posts_from_list(body(response).await?, None).await
    }

    async fn action_page(&self, mut list: PostList) -> Result<ActionPage> {
        let has_more = list.order.len() >= PAGE_SIZE;
        let records: Vec<_> = list
            .order
            .into_iter()
            .filter_map(|id| list.posts.remove(&id))
            .filter(|post| post.delete_at == 0)
            .collect();
        self.resolve_profiles(records.iter().map(|post| post.user_id.as_str()))
            .await;
        let joined = self.authorized_result_rooms(&records).await?;
        let profiles = self.profiles.read().map_err(|_| Error::InvalidResponse)?;
        let posts = records
            .into_iter()
            .filter(|post| joined.contains(&post.channel_id))
            .map(|post| post.to_post(&profiles))
            .collect();
        Ok(ActionPage { posts, has_more })
    }

    async fn authorized_result_rooms(&self, posts: &[RawPost]) -> Result<HashSet<String>> {
        let rooms: HashSet<_> = posts.iter().map(|post| post.channel_id.clone()).collect();
        stream::iter(rooms.into_iter().map(|room| async move {
            match self.require_membership(&room).await {
                Ok(()) => Ok(Some(room)),
                Err(Error::Http(StatusCode::FORBIDDEN | StatusCode::NOT_FOUND)) => Ok(None),
                Err(error) => Err(error),
            }
        }))
        .buffer_unordered(8)
        .try_filter_map(|room| async { Ok(room) })
        .try_collect()
        .await
    }
}

#[cfg(test)]
mod mention_tests {
    use super::*;

    #[test]
    fn quotes_configured_keys_and_excludes_broadcast_without_losing_direct_name() {
        let profile: MentionProfile = serde_json::from_value(serde_json::json!({
            "id": "example", "username": "a-b.c", "first_name": "Ana",
            "notify_props": {
                "first_name": "true",
                "mention_keys": "@ALL, @here, @channel, Production Alert, production alert, \"last, @a-b.c"
            }
        })).unwrap();
        assert_eq!(
            profile.search_terms(),
            r#""Production Alert" "@a-b.c" "Ana""#
        );
    }

    #[test]
    fn an_empty_profile_preferences_map_keeps_the_direct_key() {
        let profile: MentionProfile = serde_json::from_value(serde_json::json!({
            "id": "example", "username": "a-b.c"
        }))
        .unwrap();
        assert_eq!(profile.search_terms(), r#""@a-b.c""#);
    }
}
