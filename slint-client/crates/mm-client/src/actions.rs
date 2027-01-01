use futures_util::{StreamExt, stream};
use std::collections::{HashMap, HashSet};

use reqwest::{Method, StatusCode, header};
use serde::{Deserialize, Serialize};

use super::{Client, Error, Post, PostList, RawChannel, RawPost, Result, body, checked};
mod channel_files;
mod file_search;
pub use channel_files::{ChannelFilesBefore, ChannelFilesPage};
pub use file_search::{FileSearchHit, FileSearchPage, FileSearchTarget};

const PAGE_SIZE: usize = 40;
const POST_IDS_BATCH: usize = 1000;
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
    /// Server order before client-side access filtering, used only for message search.
    pub search_order: Vec<String>,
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
        self.search_posts_with_access(terms, page, false).await.0
    }

    /// Fetch a page and, when older snippets are visible, return their fresh
    /// room allowlist independently of the page's success.
    pub async fn search_posts_with_access(
        &self,
        terms: &str,
        page: u32,
        recheck_visible: bool,
    ) -> (Result<ActionPage>, Option<HashSet<String>>) {
        self.search_posts_with_access_updates(
            terms,
            page,
            recheck_visible,
            |_| async {},
            |_| async {},
        )
        .await
    }

    /// Deliver confirmed point denials and the directory snapshot as they arrive.
    /// The directory can still contain a room denied by a point check.
    pub async fn search_posts_with_access_updates<RoomUpdate, DirectoryUpdate>(
        &self,
        terms: &str,
        page: u32,
        recheck_visible: bool,
        room_revoked: impl FnMut(String) -> RoomUpdate,
        directory_checked: impl FnOnce(HashSet<String>) -> DirectoryUpdate,
    ) -> (Result<ActionPage>, Option<HashSet<String>>)
    where
        RoomUpdate: Future<Output = ()>,
        DirectoryUpdate: Future<Output = ()>,
    {
        self.search_scoped_posts_with_access_updates(
            terms,
            page,
            recheck_visible,
            None,
            None,
            room_revoked,
            directory_checked,
        )
        .await
    }

    /// Team-scoped variant of the message search; date offsets are seconds east of UTC.
    pub async fn search_scoped_posts_with_access_updates<RoomUpdate, DirectoryUpdate>(
        &self,
        terms: &str,
        page: u32,
        recheck_visible: bool,
        team: Option<&str>,
        time_zone_offset: Option<i32>,
        mut room_revoked: impl FnMut(String) -> RoomUpdate,
        directory_checked: impl FnOnce(HashSet<String>) -> DirectoryUpdate,
    ) -> (Result<ActionPage>, Option<HashSet<String>>)
    where
        RoomUpdate: Future<Output = ()>,
        DirectoryUpdate: Future<Output = ()>,
    {
        let terms = terms.trim();
        if terms.is_empty() {
            return (Err(Error::InvalidInput("Enter a message search.")), None);
        }
        let list =
            self.search_post_list(terms, page, false, team, time_zone_offset)
                .await
                .and_then(|list| {
                    if list.order.iter().any(|id| {
                        id.is_empty() || list.posts.get(id).is_none_or(|post| &post.id != id)
                    }) {
                        return Err(Error::InvalidResponse);
                    }
                    Ok(list)
                });
        let directory = async {
            if !recheck_visible {
                return Ok(None);
            }
            // One complete joined-channel snapshot covers all retained pages,
            // including rooms not represented in the next search response.
            let rooms: Vec<RawChannel> = self.get(&["users", "me", "channels"]).await?;
            Ok(Some(
                rooms
                    .into_iter()
                    .filter(|room| room.delete_at == 0)
                    .map(|room| room.id)
                    .collect::<HashSet<_>>(),
            ))
        };
        let (order, records, page_error) = match list {
            Ok(list) => (list.order.clone(), Self::result_records(list), None),
            Err(error) => (Vec::new(), Vec::new(), Some(error)),
        };
        let checks = self.result_room_checks(&records);
        tokio::pin!(checks);
        let mut granted = HashSet::new();
        let mut denied = HashSet::new();
        let mut error = page_error;
        while let Some((room, access)) = checks.next().await {
            match access {
                Ok(()) => {
                    granted.insert(room);
                }
                Err(check_error) => {
                    let revoked = matches!(check_error.status(), Some(403 | 404));
                    if recheck_visible && revoked {
                        room_revoked(room.clone()).await;
                    }
                    denied.insert(room);
                    if check_error.is_unauthorized() || !revoked && error.is_none() {
                        error = Some(check_error);
                    }
                }
            }
        }
        // Take the complete membership view after the point checks, so even
        // rooms absent from this page are checked near the publish boundary.
        let mut retained = match directory.await {
            Ok(retained) => retained,
            Err(error) => {
                directory_checked(HashSet::new()).await;
                return (Err(error), Some(HashSet::new()));
            }
        };
        if let Some(rooms) = &mut retained {
            for room in denied {
                rooms.remove(&room);
            }
            directory_checked(rooms.clone()).await;
            granted.retain(|room| rooms.contains(room));
        }
        if let Some(error) = error {
            return (Err(error), retained);
        }
        // A short page may have been filtered after the offset was applied.
        let has_more = !order.is_empty() && order.len() <= PAGE_SIZE;
        let page = self
            .make_action_page(records, &granted, has_more, order)
            .await;
        (page, retained)
    }

    /// Refresh a loaded search window in its original order. The batch post
    /// route reads current post records independently of the search index.
    pub async fn refresh_search_results(&self, targets: &[(String, String)]) -> Result<Vec<Post>> {
        let mut records = Vec::new();
        for batch in targets.chunks(POST_IDS_BATCH) {
            let ids: Vec<_> = batch.iter().map(|(id, _)| id.as_str()).collect();
            let response = checked(
                self.request(Method::POST, &["posts", "ids"])?
                    .header(header::CACHE_CONTROL, "no-cache, no-store")
                    .json(&ids)
                    .send()
                    .await,
            );
            let posts: Vec<RawPost> = match response {
                Err(Error::Http(StatusCode::NOT_FOUND)) => continue,
                response => body(response?).await?,
            };
            let mut by_id = HashMap::with_capacity(posts.len());
            for post in posts {
                if by_id.insert(post.id.clone(), post).is_some() {
                    return Err(Error::InvalidResponse);
                }
            }
            for (id, channel) in batch {
                if let Some(post) = by_id.remove(id) {
                    if post.channel_id != *channel {
                        return Err(Error::InvalidResponse);
                    }
                    if post.delete_at == 0 {
                        records.push(post);
                    }
                }
            }
            if !by_id.is_empty() {
                return Err(Error::InvalidResponse);
            }
        }
        // The batch route can grant public content access to non-members.
        // Apply the search panel's joined-room rule once per returned room.
        let mut joined = HashSet::new();
        let rooms: HashSet<_> = records.iter().map(|post| post.channel_id.clone()).collect();
        let checks = stream::iter(rooms.into_iter().map(|room| async move {
            let access = self.require_membership(&room).await;
            (room, access)
        }))
        .buffer_unordered(8);
        tokio::pin!(checks);
        while let Some((room, access)) = checks.next().await {
            match access {
                Ok(()) => {
                    joined.insert(room);
                }
                Err(Error::Http(StatusCode::FORBIDDEN | StatusCode::NOT_FOUND)) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(self
            .make_action_page(records, &joined, false, Vec::new())
            .await?
            .posts)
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
        let list = self
            .search_post_list(&terms, page, true, None, None)
            .await?;
        self.action_page(list).await
    }

    async fn search_post_list(
        &self,
        terms: &str,
        page: u32,
        any: bool,
        team: Option<&str>,
        time_zone_offset: Option<i32>,
    ) -> Result<PostList> {
        let path = ["teams", team.unwrap_or_default(), "posts", "search"];
        let mut query = serde_json::json!({
            "terms": terms,
            "page": page,
            "per_page": PAGE_SIZE,
            "is_or_search": any,
            "include_deleted_channels": false,
        });
        if let Some(offset) = time_zone_offset {
            query["time_zone_offset"] = offset.into();
        }
        let response = checked(
            self.request(
                Method::POST,
                if team.is_some() { &path } else { &path[2..] },
            )?
            .json(&query)
            .send()
            .await,
        )?;
        body(response).await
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
        self.open_original_observing_membership(id, false, |_, _| {})
            .await
    }

    pub async fn open_followed_original(&self, root: &str) -> Result<OpenOriginal> {
        self.open_original_observing_membership(root, true, |_, _| {})
            .await
    }

    /// Report a missing exact self-membership with the verified channel and team.
    pub async fn open_original_observing_membership(
        &self,
        id: &str,
        include_thread: bool,
        on_missing: impl FnOnce(&str, &str),
    ) -> Result<OpenOriginal> {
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
        if let Err(error) = self.require_membership(channel_id).await {
            if error.status() == Some(404) && (channel.direct() || !channel.team_id.is_empty()) {
                on_missing(&channel.id, &channel.team_id);
            }
            return Err(error);
        }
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

    fn result_records(mut list: PostList) -> Vec<RawPost> {
        list.order
            .into_iter()
            .filter_map(|id| list.posts.remove(&id))
            .filter(|post| post.delete_at == 0)
            .collect()
    }

    async fn action_page(&self, list: PostList) -> Result<ActionPage> {
        let has_more = list.order.len() >= PAGE_SIZE;
        let records = Self::result_records(list);
        let mut joined = HashSet::new();
        for (room, result) in self.result_room_checks(&records).collect::<Vec<_>>().await {
            match result {
                Ok(()) => {
                    joined.insert(room);
                }
                Err(Error::Http(StatusCode::FORBIDDEN | StatusCode::NOT_FOUND)) => {}
                Err(error) => return Err(error),
            }
        }
        self.make_action_page(records, &joined, has_more, Vec::new())
            .await
    }

    async fn make_action_page(
        &self,
        mut records: Vec<RawPost>,
        joined: &HashSet<String>,
        has_more: bool,
        search_order: Vec<String>,
    ) -> Result<ActionPage> {
        records.retain(|post| joined.contains(&post.channel_id));
        self.resolve_profiles(records.iter().map(|post| post.user_id.as_str()))
            .await;
        let profiles = self.profiles.read().map_err(|_| Error::InvalidResponse)?;
        let posts = records
            .into_iter()
            .map(|post| post.to_post(&profiles))
            .collect();
        Ok(ActionPage {
            posts,
            has_more,
            search_order,
        })
    }

    fn result_room_checks(
        &self,
        posts: &[RawPost],
    ) -> impl futures_util::Stream<Item = (String, Result<()>)> + use<'_> {
        let rooms: HashSet<_> = posts.iter().map(|post| post.channel_id.clone()).collect();
        stream::iter(rooms.into_iter().map(move |room| async move {
            let access = self.require_membership(&room).await;
            (room, access)
        }))
        .buffer_unordered(8)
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

#[cfg(test)]
mod search_tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        time::timeout,
    };

    pub(super) async fn read_request(connection: &mut tokio::net::TcpStream) -> (String, Vec<u8>) {
        let mut request = Vec::new();
        loop {
            let mut buffer = [0; 1024];
            let n = connection.read(&mut buffer).await.unwrap();
            assert!(n > 0);
            request.extend_from_slice(&buffer[..n]);
            let Some(end) = request.windows(4).position(|part| part == b"\r\n\r\n") else {
                continue;
            };
            let header = std::str::from_utf8(&request[..end]).unwrap();
            let length = header
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .map_or(0, |(_, value)| value.trim().parse::<usize>().unwrap());
            if request.len() >= end + 4 + length {
                return (
                    header.lines().next().unwrap().to_owned(),
                    request[end + 4..end + 4 + length].to_vec(),
                );
            }
        }
    }

    #[tokio::test]
    async fn scoped_search_preserves_the_signed_offset_terms_and_page() {
        timeout(Duration::from_secs(5), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = format!("http://{}/", listener.local_addr().unwrap());
            let terms = r#"from:reader on:2024-02-29 "точная фраза" -in:off-topic"#;
            let fixture = tokio::spawn(async move {
                for expected_page in [None, Some(0), Some(2)] {
                    let (mut connection, _) = listener.accept().await.unwrap();
                    let (method, payload) = read_request(&mut connection).await;
                    let response = if let Some(page) = expected_page {
                        assert_eq!(method, "POST /api/v4/teams/active-team/posts/search HTTP/1.1");
                        assert_eq!(serde_json::from_slice::<serde_json::Value>(&payload).unwrap(), json!({
                            "terms": terms, "page": page, "per_page": PAGE_SIZE,
                            "is_or_search": false, "include_deleted_channels": false,
                            "time_zone_offset": -18_000,
                        }));
                        json!({"order":[],"posts":{}})
                    } else {
                        assert_eq!(method, "GET /api/v4/users/me HTTP/1.1");
                        json!({"id":"reader","username":"reader"})
                    };
                    let body = response.to_string();
                    let reply = format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len());
                    connection.write_all(reply.as_bytes()).await.unwrap();
                }
            });
            let client = Client::resume(&address, "synthetic-token").await.unwrap();
            for page in [0, 2] {
                let (result, _) = client.search_scoped_posts_with_access_updates(
                    terms, page, false, Some("active-team"), Some(-18_000),
                    |_| async {}, |_| async {},
                ).await;
                assert!(result.unwrap().posts.is_empty());
            }
            fixture.await.unwrap();
        }).await.unwrap();
    }

    #[tokio::test]
    async fn search_sends_the_exact_page_and_keeps_progress_after_access_filtering() {
        timeout(Duration::from_secs(5), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = format!("http://{}/", listener.local_addr().unwrap());
            let fixture = tokio::spawn(async move {
                for _ in 0..4 {
                    let (mut connection, _) = listener.accept().await.unwrap();
                    let (method, payload) = read_request(&mut connection).await;
                    let (status, response) = match method.strip_suffix(" HTTP/1.1").unwrap() {
                        "GET /api/v4/users/me" =>
                            ("200 OK", json!({"id":"reader","username":"reader"})),
                        "POST /api/v4/posts/search" => {
                            let sent: serde_json::Value = serde_json::from_slice(&payload).unwrap();
                            assert_eq!(sent["terms"], "from:reader exact");
                            assert_eq!(sent["page"], 2);
                            assert_eq!(sent["per_page"], PAGE_SIZE);
                            let post = |id, channel| json!({
                                "id":id, "channel_id":channel,"user_id":"reader","message":"fixture","create_at":10
                            });
                            ("200 OK", json!({
                                "order":["second","hidden","first"],
                                "posts":{"first":post("first","joined"),"second":post("second","joined"),"hidden":post("hidden","revoked")}
                            }))
                        }
                        "GET /api/v4/channels/joined/members/reader" =>
                            ("200 OK", json!({"channel_id":"joined","user_id":"reader"})),
                        "GET /api/v4/channels/revoked/members/reader" =>
                            ("403 Forbidden", json!({})),
                        _ => panic!("unexpected request {method}"),
                    };
                    let body = response.to_string();
                    let response = format!(
                        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()
                    );
                    connection.write_all(response.as_bytes()).await.unwrap();
                }
            });
            let client = Client::resume(&address, "synthetic-token").await.unwrap();
            let page = client.search_posts("from:reader exact", 2).await.unwrap();
            fixture.await.unwrap();
            assert!(page.has_more, "a short and locally filtered page can still advance");
            assert_eq!(page.search_order, ["second", "hidden", "first"]);
            assert_eq!(page.posts.iter().map(|post| post.id.as_str()).collect::<Vec<_>>(), ["second", "first"]);
        }).await.unwrap();
    }
    #[tokio::test]
    async fn search_continuation_reports_revoked_and_absent_rooms_even_if_another_check_fails() {
        timeout(Duration::from_secs(5), async {
            for (denial, other_fails) in [("403 Forbidden", false), ("404 Not Found", true)] {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let address = format!("http://{}/", listener.local_addr().unwrap());
                let fixture = tokio::spawn(async move {
                    let mut second = false;
                    let mut directories = 0;
                    for _ in 0..(9 + usize::from(other_fails)) {
                        let (mut connection, _) = listener.accept().await.unwrap();
                        let (method, payload) = read_request(&mut connection).await;
                        let post = |id, channel| json!({
                            "id":id,"channel_id":channel,"user_id":"reader","message":"fixture","create_at":10
                        });
                        let channel = |id| json!({"id":id,"type":"P","name":id,"display_name":id});
                        let (status, response) = match method.strip_suffix(" HTTP/1.1").unwrap() {
                            "GET /api/v4/users/me" => ("200 OK", json!({"id":"reader","username":"reader"})),
                            "POST /api/v4/posts/search" => {
                                let sent: serde_json::Value = serde_json::from_slice(&payload).unwrap();
                                second = sent["page"] == 1;
                                if !second {
                                    ("200 OK", json!({
                                        "order":["a0","c0","d0"],
                                        "posts":{"a0":post("a0","a"),"c0":post("c0","c"),"d0":post("d0","d")}
                                    }))
                                } else {
                                    let mut order = vec!["a1","c1"];
                                    let mut posts = json!({"a1":post("a1","a"),"c1":post("c1","c")});
                                    if other_fails {
                                        order.push("b1");
                                        posts["b1"] = post("b1","b");
                                    }
                                    ("200 OK", json!({"order":order,"posts":posts}))
                                }
                            }
                            "GET /api/v4/channels/a/members/reader" if second => (denial, json!({})),
                            "GET /api/v4/channels/a/members/reader" => ("200 OK", json!({"channel_id":"a","user_id":"reader"})),
                            "GET /api/v4/channels/c/members/reader" => ("200 OK", json!({"channel_id":"c","user_id":"reader"})),
                            "GET /api/v4/channels/d/members/reader" if !second => ("200 OK", json!({"channel_id":"d","user_id":"reader"})),
                            "GET /api/v4/channels/b/members/reader" if second && other_fails =>
                                ("503 Service Unavailable", json!({})),
                            "GET /api/v4/users/me/channels" if second => {
                                directories += 1;
                                // A remains in the directory response, but its point check
                                // denied access. D is absent from the new page and directory.
                                ("200 OK", json!([channel("a"),channel("b"),channel("c")]))
                            }
                            _ => panic!("unexpected request {method}"),
                        };
                        let body = response.to_string();
                        let response = format!(
                            "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()
                        );
                        connection.write_all(response.as_bytes()).await.unwrap();
                    }
                    assert_eq!(directories, 1);
                });
                let client = Client::resume(&address, "synthetic-token").await.unwrap();
                let first = client.search_posts("fixture", 0).await.unwrap();
                let (second, retained) = client.search_posts_with_access("fixture", 1, true).await;
                fixture.await.unwrap();
                assert_eq!(first.posts.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(), ["a0","c0","d0"]);
                let rooms = retained.unwrap();
                assert!(!rooms.contains("a"));
                assert!(!rooms.contains("d"));
                assert!(rooms.contains("c"));
                if other_fails {
                    assert_eq!(second.unwrap_err().status(), Some(503));
                    assert!(!rooms.contains("b"));
                } else {
                    let page = second.unwrap();
                    assert_eq!(page.posts.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(), ["c1"]);
                    assert!(page.has_more);
                }
            }
        }).await.unwrap();
    }
}
