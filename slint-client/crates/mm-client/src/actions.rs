use std::collections::HashSet;

use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize};

use super::{
    ChannelMember, Client, Error, Post, PostList, RawChannel, RawPost, Result, body, checked,
};

const PAGE_SIZE: usize = 40;
const CONTEXT_SIZE: &str = "30";
const FLAGGED_POST: &str = "flagged_post";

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
        let response = checked(
            self.request(Method::POST, &["posts", "search"])?
                .json(&serde_json::json!({
                    "terms": terms,
                    "page": page,
                    "per_page": PAGE_SIZE,
                    "is_or_search": false,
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

    pub async fn open_original(&self, id: &str) -> Result<OpenOriginal> {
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
            if post.root_id.is_empty() {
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

    async fn require_membership(&self, channel_id: &str) -> Result<()> {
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
        let profiles = self.profiles.read().map_err(|_| Error::InvalidResponse)?;
        let posts = records
            .into_iter()
            .map(|post| post.to_post(&profiles))
            .collect();
        Ok(ActionPage { posts, has_more })
    }
}
