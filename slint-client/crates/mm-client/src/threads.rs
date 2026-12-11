use reqwest::{Method, StatusCode};
use serde::Deserialize;
use std::collections::HashMap;

use super::{Client, Error, Post, RawPost, Result, body, checked};

const PAGE_SIZE: usize = 40;

#[derive(Deserialize)]
struct RawThread {
    id: String,
    post: Option<RawPost>,
    #[serde(default)]
    unread_replies: u32,
    #[serde(default)]
    unread_mentions: u32,
}

#[derive(Deserialize)]
struct RawThreads {
    #[serde(default)]
    threads: Option<Vec<RawThread>>,
}

#[derive(Debug)]
pub struct FollowedThread {
    pub root: Post,
    pub room_name: String,
    pub unread_replies: u32,
    pub unread_mentions: u32,
}

#[derive(Debug)]
pub struct FollowedPage {
    pub threads: Vec<FollowedThread>,
    pub older_than: Option<String>,
}

impl Client {
    pub async fn followed_threads(&self, team: &str, before: Option<&str>) -> Result<FollowedPage> {
        let mut req = self
            .request(
                Method::GET,
                &["users", &self.me().id, "teams", team, "threads"],
            )?
            .query(&[("per_page", PAGE_SIZE)])
            .query(&[("threadsOnly", "true")]);
        if let Some(before) = before {
            req = req.query(&[("before", before)]);
        }
        let result: RawThreads = body(checked(req.send().await)?).await?;
        let records = result.threads.unwrap_or_default();
        let older_than = if records.len() >= PAGE_SIZE {
            records
                .last()
                .map(|row| row.id.clone())
                .filter(|id| Some(id.as_str()) != before)
        } else {
            None
        };
        // Request the same directory that powers the sidebar before presenting
        // snippets. A stale thread row is not permission to show a revoked room.
        let rooms: HashMap<_, _> = self
            .rooms(team)
            .await?
            .into_iter()
            .map(|room| (room.id, room.name))
            .collect();
        let posts: Vec<_> =
            records
                .into_iter()
                .filter_map(|row| {
                    let post = row.post?;
                    let room = rooms.get(&post.channel_id)?;
                    (post.id == row.id && post.root_id.is_empty() && post.delete_at == 0)
                        .then_some((post, room.clone(), row.unread_replies, row.unread_mentions))
                })
                .collect();
        self.resolve_profiles(posts.iter().map(|(raw, _, _, _)| raw.user_id.as_str()))
            .await;
        let profiles = self.profiles.read().map_err(|_| Error::InvalidResponse)?;
        Ok(FollowedPage {
            threads: posts
                .into_iter()
                .map(
                    |(raw, room_name, unread_replies, unread_mentions)| FollowedThread {
                        root: raw.to_post(&profiles),
                        room_name,
                        unread_replies,
                        unread_mentions,
                    },
                )
                .collect(),
            older_than,
        })
    }

    pub async fn is_following_thread(&self, team: &str, root: &str) -> Result<bool> {
        let result: Result<RawThread> = self
            .get(&["users", &self.me().id, "teams", team, "threads", root])
            .await;
        match result {
            Ok(row) if row.id == root => Ok(true),
            Ok(_) => Err(Error::InvalidResponse),
            Err(Error::Http(StatusCode::NOT_FOUND)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub async fn set_thread_following(&self, team: &str, root: &str, follow: bool) -> Result<()> {
        checked(
            self.request(
                if follow { Method::PUT } else { Method::DELETE },
                &[
                    "users",
                    &self.me().id,
                    "teams",
                    team,
                    "threads",
                    root,
                    "following",
                ],
            )?
            .send()
            .await,
        )?;
        Ok(())
    }
}
