use reqwest::{Method, StatusCode};
use serde::Deserialize;
use std::collections::HashMap;

use super::{Client, Error, Post, RawPost, Result, body, checked};

#[cfg(test)]
mod read_test;

const PAGE_SIZE: usize = 40;

#[derive(Deserialize)]
struct RawThread {
    id: String,
    post: Option<RawPost>,
    #[serde(default)]
    unread_replies: u32,
    #[serde(default)]
    unread_mentions: u32,
    #[serde(default)]
    last_reply_at: u64,
    #[serde(default)]
    last_viewed_at: u64,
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
    pub last_reply_at: u64,
}

#[derive(Debug)]
pub struct FollowedPage {
    pub threads: Vec<FollowedThread>,
    pub older_than: Option<String>,
}

#[derive(Debug)]
pub struct ThreadReadState {
    pub unread_replies: u32,
    pub unread_mentions: u32,
    pub last_reply_at: u64,
}

impl From<RawThread> for ThreadReadState {
    fn from(row: RawThread) -> Self {
        Self {
            unread_replies: row.unread_replies,
            unread_mentions: row.unread_mentions,
            last_reply_at: row.last_reply_at,
        }
    }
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
        let posts: Vec<_> = records
            .into_iter()
            .filter_map(|row| {
                let post = row.post?;
                let room = rooms.get(&post.channel_id)?;
                (post.id == row.id && post.root_id.is_empty() && post.delete_at == 0).then_some((
                    post,
                    room.clone(),
                    row.unread_replies,
                    row.unread_mentions,
                    row.last_reply_at,
                ))
            })
            .collect();
        self.resolve_profiles(posts.iter().map(|(raw, _, _, _, _)| raw.user_id.as_str()))
            .await;
        let profiles = self.profiles.read().map_err(|_| Error::InvalidResponse)?;
        Ok(FollowedPage {
            threads: posts
                .into_iter()
                .map(
                    |(raw, room_name, unread_replies, unread_mentions, last_reply_at)| {
                        FollowedThread {
                            root: raw.to_post(&profiles),
                            room_name,
                            unread_replies,
                            unread_mentions,
                            last_reply_at,
                        }
                    },
                )
                .collect(),
            older_than,
        })
    }

    async fn followed_thread(&self, team: &str, root: &str) -> Result<RawThread> {
        let row: RawThread = self
            .get(&["users", &self.me().id, "teams", team, "threads", root])
            .await?;
        if row.id != root {
            return Err(Error::InvalidResponse);
        }
        Ok(row)
    }

    pub async fn mark_followed_thread_read_through(
        &self,
        team: &str,
        root: &str,
        displayed_at: u64,
    ) -> Result<ThreadReadState> {
        let row = self.followed_thread(team, root).await?;
        // The cutoff is inclusive for replies. Stock 12.0.1 can still count a
        // mention exactly at that timestamp. Adding 1 ms could consume a later
        // reply, including one that lands between this GET and our PUT.
        let Some(through) = read_through(displayed_at, row.last_reply_at, row.last_viewed_at)
        else {
            return Ok(row.into());
        };
        let response = checked(
            self.request(
                Method::PUT,
                &[
                    "users",
                    &self.me().id,
                    "teams",
                    team,
                    "threads",
                    root,
                    "read",
                    &through.to_string(),
                ],
            )?
            .send()
            .await,
        )?;
        let updated: RawThread = body(response).await?;
        if updated.id != root {
            return Err(Error::InvalidResponse);
        }
        Ok(updated.into())
    }

    /// Reset the read position to the root so the thread's replies are unread.
    pub async fn mark_followed_thread_unread(
        &self,
        team: &str,
        root: &str,
    ) -> Result<ThreadReadState> {
        let post: RawPost = self.get(&["posts", root]).await?;
        if post.id != root || !post.root_id.is_empty() || post.delete_at != 0 {
            return Err(Error::Http(StatusCode::NOT_FOUND));
        }
        if !self
            .rooms(team)
            .await?
            .iter()
            .any(|room| room.id == post.channel_id)
        {
            return Err(Error::Http(StatusCode::FORBIDDEN));
        }
        self.require_membership(&post.channel_id).await?;
        // Check subscription and the receipt after authorization. Another session
        // may have marked the thread read while the channel checks were pending.
        let row = self.followed_thread(team, root).await?;
        if row.last_reply_at == 0 {
            return Err(Error::InvalidInput(
                "This thread has no replies to mark unread.",
            ));
        }
        // A newer receipt may already have made this thread unread on another device.
        if row.unread_replies != 0 || row.unread_mentions != 0 {
            return Ok(row.into());
        }
        let response = checked(
            self.request(
                Method::POST,
                &[
                    "users",
                    &self.me().id,
                    "teams",
                    team,
                    "threads",
                    root,
                    "set_unread",
                    root,
                ],
            )?
            .send()
            .await,
        )?;
        let updated: RawThread = body(response).await?;
        if updated.id != root {
            return Err(Error::InvalidResponse);
        }
        self.require_membership(&post.channel_id).await?;
        Ok(updated.into())
    }

    pub async fn is_following_thread(&self, team: &str, root: &str) -> Result<bool> {
        match self.followed_thread(team, root).await {
            Ok(_) => Ok(true),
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

fn read_through(displayed_at: u64, last_reply_at: u64, last_viewed_at: u64) -> Option<u64> {
    let bound = displayed_at.min(last_reply_at);
    (bound > last_viewed_at).then_some(bound)
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn mark_unread_checks_for_another_sessions_read_after_access_checks() {
        use super::Client;
        use std::{
            sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
            },
            time::Duration,
        };
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
            time::timeout,
        };

        timeout(Duration::from_secs(6), async {
            for second_session_reads in [true, false] {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let address = format!("http://{}/", listener.local_addr().unwrap());
                let writes = Arc::new(AtomicUsize::new(0));
                let observed = writes.clone();
                let fixture = tokio::spawn(async move {
                    let mut unread = 1;
                    loop {
                        let (mut stream, _) = listener.accept().await.unwrap();
                        let mut received = Vec::new();
                        while !received.windows(4).any(|window| window == b"\r\n\r\n") {
                            let mut chunk = [0; 1024];
                            let size = stream.read(&mut chunk).await.unwrap();
                            assert_ne!(size, 0);
                            received.extend_from_slice(&chunk[..size]);
                        }
                        let request = std::str::from_utf8(&received).unwrap().lines().next().unwrap();
                        let response = match request.strip_suffix(" HTTP/1.1").unwrap() {
                            "GET /api/v4/users/me" => serde_json::json!({"id":"reader","username":"fixture"}),
                            "GET /api/v4/posts/root" => serde_json::json!({
                                "id":"root","channel_id":"room","user_id":"peer","message":"root","create_at":50
                            }),
                            "GET /api/v4/users/me/channels" => serde_json::json!([{
                                "id":"room","team_id":"team","type":"P","display_name":"Fixture","name":"fixture"
                            }]),
                            "GET /api/v4/users/me/teams/team/channels/members" =>
                                serde_json::json!([{"channel_id":"room"}]),
                            "GET /api/v4/channels/room/members/reader" => {
                                if second_session_reads && observed.load(Ordering::Relaxed) == 0 {
                                    unread = 0;
                                }
                                serde_json::json!({"channel_id":"room","user_id":"reader"})
                            }
                            "GET /api/v4/users/reader/teams/team/threads/root" =>
                                serde_json::json!({"id":"root","unread_replies":unread,"last_reply_at":120}),
                            "POST /api/v4/users/reader/teams/team/threads/root/set_unread/root" => {
                                observed.fetch_add(1, Ordering::Relaxed);
                                serde_json::json!({"id":"root","unread_replies":3,"last_reply_at":120})
                            }
                            _ => panic!("unexpected fixture request {request}"),
                        }.to_string();
                        let bytes = format!(
                            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{response}",
                            response.len()
                        );
                        stream.write_all(bytes.as_bytes()).await.unwrap();
                    }
                });
                let client = Client::resume(&address, "fixture-token").await.unwrap();
                let updated = client.mark_followed_thread_unread("team", "root").await.unwrap();
                fixture.abort();
                assert_eq!(writes.load(Ordering::Relaxed), usize::from(second_session_reads));
                assert_eq!(updated.unread_replies, if second_session_reads { 3 } else { 1 });
            }
        }).await.unwrap();
    }

    #[test]
    fn receipts_are_bounded_and_never_intentionally_go_backwards() {
        assert_eq!(super::read_through(100, 120, 80), Some(100));
        assert_eq!(super::read_through(100, 90, 80), Some(90));
        assert_eq!(super::read_through(100, 120, 110), None);
        assert_eq!(super::read_through(0, 120, 0), None);
    }
}
