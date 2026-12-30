use futures_util::{StreamExt, TryStreamExt, stream};
use reqwest::{Method, StatusCode, header};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};

use super::file_search::{FileSearchHit, FileSearchTarget};
use super::{Client, Error, RawChannel, Result, body, checked};

const HISTORY_PAGE_SIZE: usize = 30;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChannelFilesBefore {
    channel_id: String,
    post_id: String,
    created_at: i64,
}

#[derive(Debug)]
pub struct ChannelFilesPage {
    pub files: Vec<FileSearchHit>,
    pub older: Option<ChannelFilesBefore>,
    /// Continuing moves strictly before a full window with one timestamp.
    pub may_skip_at_boundary: bool,
}

#[derive(Deserialize)]
struct HistoryPage {
    order: Vec<String>,
    posts: HashMap<String, AttachmentPost>,
    #[serde(default)]
    prev_post_id: String,
}

#[derive(Deserialize)]
struct AttachmentPost {
    id: String,
    channel_id: String,
    create_at: i64,
    #[serde(default)]
    root_id: String,
    delete_at: i64,
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    file_ids: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct AttachmentInfo {
    id: String,
    post_id: String,
    channel_id: String,
    name: String,
    create_at: i64,
    delete_at: i64,
}

impl AttachmentPost {
    fn attachment_ids(&self) -> &[String] {
        if self.delete_at != 0 || self.kind == "burn_on_read" {
            return &[];
        }
        self.file_ids.as_deref().unwrap_or_default()
    }

    fn file(&self, info: AttachmentInfo) -> Option<FileSearchHit> {
        (info.post_id == self.id
            && info.channel_id == self.channel_id
            && info.delete_at == 0
            && valid_id(&info.id)
            && !info.name.is_empty()
            && !info.name.chars().any(char::is_control)
            && self.attachment_ids().contains(&info.id))
        .then(|| FileSearchHit {
            target: FileSearchTarget {
                file_id: info.id,
                post_id: self.id.clone(),
                channel_id: self.channel_id.clone(),
            },
            name: info.name,
            created_at: info.create_at,
            thread_reply: !self.root_id.is_empty(),
        })
    }
}

impl HistoryPage {
    fn window(
        mut self,
        channel: &str,
        before: Option<&ChannelFilesBefore>,
    ) -> Result<(Vec<AttachmentPost>, Option<ChannelFilesBefore>, bool)> {
        if self.order.len() > HISTORY_PAGE_SIZE + 1 {
            return Err(Error::InvalidResponse);
        }
        // The posts map can also contain thread parents outside this window.
        let full = self.order.len() > HISTORY_PAGE_SIZE;
        let mut ordered = Vec::with_capacity(self.order.len());
        let mut ceiling = before.map_or(i64::MAX, |cursor| cursor.created_at.saturating_sub(1));
        for id in self.order {
            let post = self.posts.remove(&id).ok_or(Error::InvalidResponse)?;
            if !valid_id(&id)
                || post.id != id
                || post.channel_id != channel
                || post.create_at > ceiling
                || before.is_some_and(|cursor| cursor.post_id == id)
            {
                return Err(Error::InvalidResponse);
            }
            ceiling = post.create_at;
            ordered.push(post);
        }

        let mut may_skip_at_boundary = false;
        if full {
            let overflow_time = ordered[HISTORY_PAGE_SIZE].create_at;
            // "before" is strictly before the anchor timestamp on stock.
            // If possible, carry an equal-timestamp suffix into the next window.
            if let Some(index) = ordered
                .iter()
                .rposition(|post| post.create_at > overflow_time)
            {
                ordered.truncate(index + 1);
            } else {
                may_skip_at_boundary = true;
            }
        }
        let can_continue = full || !self.prev_post_id.is_empty();
        let older = ordered
            .last()
            .filter(|_| can_continue)
            .map(|post| ChannelFilesBefore {
                channel_id: channel.to_owned(),
                post_id: post.id.clone(),
                created_at: post.create_at,
            });
        Ok((ordered, older, may_skip_at_boundary))
    }
}

impl Client {
    /// Read one bounded history window. The file index is independent of this
    /// API. The client keeps only verified attachment metadata.
    pub async fn channel_files_page(
        &self,
        team: &str,
        channel: &str,
        before: Option<&ChannelFilesBefore>,
    ) -> Result<ChannelFilesPage> {
        if before.is_some_and(|before| before.channel_id != channel) {
            return Err(Error::InvalidInput(
                "History cursor belongs to a different channel.",
            ));
        }
        self.require_channel_files_access(team, channel).await?;
        let mut request = self
            .request(Method::GET, &["channels", channel, "posts"])?
            .header(header::CACHE_CONTROL, "no-cache, no-store")
            .query(&[
                ("per_page", (HISTORY_PAGE_SIZE + 1).to_string()),
                ("collapsedThreads", "false".to_owned()),
                ("skipFetchThreads", "true".to_owned()),
            ]);
        if let Some(before) = before {
            request = request.query(&[("before", before.post_id.as_str())]);
        }

        let list: HistoryPage = body(checked(request.send().await)?).await?;
        let (posts, older, may_skip_at_boundary) = list.window(channel, before)?;
        let mut files = Vec::new();
        let mut seen = HashSet::new();
        let batches = stream::iter(
            posts
                .into_iter()
                .filter(|post| !post.attachment_ids().is_empty())
                .map(|post| async move { self.channel_post_files(&post).await }),
        )
        .buffered(4)
        .try_collect::<Vec<_>>()
        .await?;
        for file in batches.into_iter().flatten() {
            if !seen.insert(file.target.file_id.clone()) {
                return Err(Error::InvalidResponse);
            }
            files.push(file);
        }
        self.require_channel_files_access(team, channel).await?;
        Ok(ChannelFilesPage {
            files,
            older,
            may_skip_at_boundary,
        })
    }

    /// Check a selected file again before opening its source post.
    pub async fn confirm_channel_file(
        &self,
        team: &str,
        target: &FileSearchTarget,
    ) -> Result<bool> {
        self.require_channel_files_access(team, &target.channel_id)
            .await?;
        if !valid_id(&target.post_id) || !valid_id(&target.file_id) {
            return Err(Error::InvalidInput("Invalid attachment destination."));
        }
        let post: AttachmentPost = match self.fresh_get(&["posts", &target.post_id]).await {
            Ok(post) => post,
            Err(error) if unavailable(error) => return Ok(false),
            Err(error) => return Err(error),
        };
        if post.id != target.post_id || post.channel_id != target.channel_id {
            return Err(Error::InvalidResponse);
        }
        let attached = post.attachment_ids().contains(&target.file_id)
            && self
                .channel_post_files(&post)
                .await?
                .iter()
                .any(|file| file.target == *target);
        self.require_channel_files_access(team, &target.channel_id)
            .await?;
        Ok(attached)
    }

    async fn channel_post_files(&self, post: &AttachmentPost) -> Result<Vec<FileSearchHit>> {
        let files: Option<Vec<AttachmentInfo>> =
            match self.fresh_get(&["posts", &post.id, "files", "info"]).await {
                Ok(files) => files,
                Err(error) if unavailable(error) => return Ok(Vec::new()),
                Err(error) => return Err(error),
            };
        // Enforce the attachment order from the exact post, not the metadata response.
        let mut by_id = HashMap::new();
        for file in files
            .unwrap_or_default()
            .into_iter()
            .filter_map(|info| post.file(info))
        {
            if by_id.insert(file.target.file_id.clone(), file).is_some() {
                return Err(Error::InvalidResponse);
            }
        }
        Ok(post
            .attachment_ids()
            .iter()
            .filter_map(|id| by_id.remove(id))
            .collect())
    }

    async fn require_channel_files_access(&self, team: &str, channel: &str) -> Result<()> {
        if !valid_id(channel) {
            return Err(Error::InvalidInput("Select a channel."));
        }
        let room: RawChannel = self.fresh_get(&["channels", channel]).await?;
        if room.id != channel {
            return Err(Error::InvalidResponse);
        }
        let in_scope = if room.direct() {
            room.team_id.is_empty()
        } else {
            !team.is_empty() && room.team_id == team
        };
        if room.delete_at != 0 || !in_scope {
            return Err(Error::Http(StatusCode::FORBIDDEN));
        }
        self.require_membership(channel).await
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn unavailable(error: Error) -> bool {
    matches!(
        error,
        Error::Http(StatusCode::FORBIDDEN | StatusCode::NOT_FOUND)
    )
}

#[cfg(test)]
mod tests;
