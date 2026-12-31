//! Mattermost v4 API client scoped to one authenticated account and installation URL.

mod actions;
mod address;
mod channels;
mod composer;
mod drafts;
mod favorites;
mod files;
mod forward;
mod live;
mod message_mutations;
mod mfa;
mod notifications;
mod presence;
mod reactions;
mod threads;

pub use actions::{
    ActionPage, ChannelFilesBefore, ChannelFilesPage, FileSearchHit, FileSearchPage,
    FileSearchTarget, OpenOriginal,
};
pub use channels::{
    ChannelEdit, ChannelMemberPermissions, ChannelPage, ChannelPostingAccess, ChannelText,
    ChannelVisibility, CheckedChannelEdit, PostingAccess, PostingRestriction, PostingUnknown,
    RosterMember, RosterPage,
};
pub use composer::CompletionName;
pub use drafts::DraftLocation;
pub use favorites::{
    SidebarCategories, SidebarCategory, SidebarCategoryChange, SidebarCategoryError,
    SidebarCategoryUpdate,
};
pub use files::{
    FileError, FileInfo, MAX_PASTED_ATTACHMENT_BYTES, MAX_POST_FILES, PreparedDownload,
};
pub use forward::{ForwardError, ForwardPost, ForwardTarget};
pub use live::LiveEvent;
pub use notifications::{
    MAX_NOTIFICATIONS, NOTIFICATION_LIFETIME, NotificationEvent, NotificationInbox,
    PreparedNotification,
};
pub use presence::{
    CUSTOM_STATUS_TEXT_LIMIT, CustomStatus, CustomStatusSnapshot, CustomStatusUpdate, Presence,
    PresenceUpdate, SelfPresence,
};
pub use reactions::ReactionCount;
use reqwest::header::{self, HeaderMap, HeaderValue};
use reqwest::{Method, Response, StatusCode, redirect};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, RwLock};
use std::time::Duration;
pub use threads::{FollowedPage, FollowedThread, ThreadReadState};
use url::Url;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Address,
    HttpsRequired,
    InvalidInput(&'static str),
    Transport,
    Redirect,
    Http(StatusCode),
    MfaRequired(StatusCode),
    MfaCodeRejected(StatusCode),
    InvalidResponse,
    MissingToken,
}

impl Error {
    pub fn status(self) -> Option<u16> {
        match self {
            Self::Http(status) | Self::MfaRequired(status) | Self::MfaCodeRejected(status) => {
                Some(status.as_u16())
            }
            _ => None,
        }
    }

    pub fn is_unauthorized(self) -> bool {
        self == Self::Http(StatusCode::UNAUTHORIZED)
    }

    pub fn may_have_sent(self) -> bool {
        matches!(
            self,
            Self::Transport | Self::InvalidResponse | Self::Redirect
        ) || matches!(self, Self::Http(status) if status.is_server_error()
                || status == StatusCode::REQUEST_TIMEOUT || status == StatusCode::CONFLICT)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Address => output.write_str(
                "Enter a Mattermost server address without credentials, query or fragment.",
            ),
            Self::HttpsRequired => output.write_str("Use HTTPS for remote Mattermost servers."),
            Self::InvalidInput(message) => output.write_str(message),
            Self::Transport => output.write_str(
                "Could not reach the Mattermost server. Check the connection and try again.",
            ),
            Self::Redirect => output.write_str(
                "The server redirected an API request. Use the final Mattermost server address.",
            ),
            Self::Http(StatusCode::UNAUTHORIZED) => output
                .write_str("Mattermost did not accept the credentials or the session expired."),
            Self::Http(StatusCode::FORBIDDEN) => {
                output.write_str("Mattermost denied access to that operation.")
            }
            Self::Http(StatusCode::NOT_FOUND) => {
                output.write_str("Mattermost could not find that resource.")
            }
            Self::Http(StatusCode::TOO_MANY_REQUESTS) => {
                output.write_str("Mattermost is rate limiting requests. Try again shortly.")
            }
            Self::MfaRequired(_) => {
                output.write_str("Enter the verification code from your authenticator app.")
            }
            Self::MfaCodeRejected(_) => {
                output.write_str("Mattermost could not verify that code. Try a current code.")
            }
            Self::Http(code) => write!(output, "Mattermost returned HTTP {}.", code.as_u16()),
            Self::InvalidResponse => {
                output.write_str("The server did not return a valid Mattermost response.")
            }
            Self::MissingToken => {
                output.write_str("Mattermost did not return an API session token.")
            }
        }
    }
}

impl std::error::Error for Error {}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct Me {
    pub id: String,
    pub username: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Team {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Room {
    pub id: String,
    pub name: String,
    pub detail: String,
    pub direct: bool,
    pub unread: u32,
    pub mentions: u32,
    pub last_post_at: i64,
    pub team_id: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Post {
    pub id: String,
    pub channel_id: String,
    pub root_id: String,
    pub user_id: String,
    pub author: String,
    pub body: String,
    pub created_at: i64,
    pub edited_at: i64,
    pub pinned: bool,
    pub system: bool,
    pub reply_count: u32,
    pub pending_id: String,
    pub files: Vec<FileInfo>,
    pub reactions: Vec<ReactionCount>,
}

struct Profiles {
    viewer: String,
    names: HashMap<String, String>,
}

type MembershipObserver = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    server: Url,
    token: Arc<str>,
    authorization: HeaderValue,
    login_session: bool,
    me: Arc<Me>,
    profiles: Arc<RwLock<Profiles>>,
    presence_changes: tokio::sync::watch::Sender<u64>,
    custom_status_changes: tokio::sync::watch::Sender<u64>,
    missing_membership: Option<MembershipObserver>,
}

impl Client {
    /// Canonical web workspace destination, validated by the same origin
    /// policy as API login. This does not start an OAuth callback or create
    /// a Postroom session.
    pub fn browser_workspace(server: &str) -> Result<Url> {
        address::normalize(server)
    }

    pub async fn login(server: &str, login: &str, secret: &str) -> Result<Self> {
        if login.trim().is_empty() {
            return Self::resume(server, secret.trim()).await;
        }
        Self::password(server, login, secret, None).await
    }

    /// Password login with Mattermost's optional TOTP token in the API JSON body.
    pub async fn login_with_mfa(
        server: &str,
        login: &str,
        password: &str,
        code: &str,
    ) -> Result<Self> {
        Self::password(server, login, password, Some(mfa::verification_code(code)?)).await
    }

    async fn password(
        server: &str,
        login: &str,
        password: &str,
        otp: Option<&str>,
    ) -> Result<Self> {
        let login = login.trim();
        if login.is_empty() || password.is_empty() {
            return Err(Error::InvalidInput("Enter your username and password."));
        }
        let server = address::normalize(server)?;
        let http = Self::transport(&server)?;

        #[derive(Serialize)]
        struct Login<'a> {
            login_id: &'a str,
            password: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            token: Option<&'a str>,
        }
        let endpoint = address::endpoint(&server, &["users", "login"])?;
        let response = mfa::checked(
            http.post(endpoint)
                .header("X-Requested-With", "XMLHttpRequest")
                .json(&Login {
                    login_id: login,
                    password,
                    token: otp,
                })
                .send()
                .await,
            otp.is_some(),
        )
        .await?;
        let token = login_token(response.headers()).ok_or(Error::MissingToken)?;
        let me = body(response).await?;
        Self::authenticated(http, server, token, me, true)
    }

    pub async fn resume(server: &str, token: &str) -> Result<Self> {
        let server = address::normalize(server)?;
        let http = Self::transport(&server)?;
        let authorization = bearer(token)?;
        let endpoint = address::endpoint(&server, &["users", "me"])?;
        let response = checked(
            http.get(endpoint)
                .header(header::AUTHORIZATION, authorization)
                .send()
                .await,
        )?;
        Self::authenticated(http, server, token.to_owned(), body(response).await?, false)
    }

    /// Only the OS credential written after users/login carries this provenance.
    pub async fn resume_saved(
        server: &str,
        token: &str,
        user_id: &str,
        login_session: bool,
    ) -> Result<Self> {
        let mut client = Self::resume(server, token).await?;
        if client.me.id != user_id {
            return Err(Error::InvalidResponse);
        }
        client.login_session = login_session;
        Ok(client)
    }

    pub fn is_login_session(&self) -> bool {
        self.login_session
    }

    /// Explicit sign-out only. Mattermost can revoke OAuth access on this route.
    pub async fn logout_current_login(&self) -> Result<()> {
        if !self.login_session {
            return Err(Error::InvalidInput(
                "This token was not issued by Postroom login.",
            ));
        }
        #[derive(Deserialize)]
        struct Reply {
            status: String,
        }
        let response = checked(
            self.request(Method::POST, &["users", "logout"])?
                .timeout(Duration::from_secs(3))
                .send()
                .await,
        )?;
        // v12.0.1 ReturnStatusOK writes 200, while OpenAPI specifies 201.
        if !matches!(response.status(), StatusCode::OK | StatusCode::CREATED)
            || body::<Reply>(response).await?.status != "OK"
        {
            return Err(Error::InvalidResponse);
        }
        Ok(())
    }

    fn transport(server: &Url) -> Result<reqwest::Client> {
        let mut builder = reqwest::Client::builder()
            .redirect(redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .user_agent(concat!("Postroom/", env!("CARGO_PKG_VERSION")));
        if address::is_loopback(server) {
            builder = builder.no_proxy();
        }
        #[cfg(feature = "native-pilot")]
        {
            // Pilot origins are plain HTTP on 127.0.0.1. Reqwest would
            // otherwise read the platform trust store while building.
            builder = builder.tls_built_in_native_certs(false);
        }
        builder.build().map_err(|_| Error::Transport)
    }

    fn authenticated(
        http: reqwest::Client,
        server: Url,
        token: String,
        me: Me,
        login_session: bool,
    ) -> Result<Self> {
        if me.id.is_empty() || me.username.is_empty() {
            return Err(Error::InvalidResponse);
        }
        let authorization = bearer(&token)?;
        let profiles = Arc::new(RwLock::new(Profiles {
            viewer: me.id.clone(),
            names: HashMap::from([(me.id.clone(), me.username.clone())]),
        }));
        Ok(Self {
            http,
            server,
            token: token.into(),
            authorization,
            login_session,
            me: Arc::new(me),
            profiles,
            presence_changes: tokio::sync::watch::channel(0).0,
            custom_status_changes: tokio::sync::watch::channel(0).0,
            missing_membership: None,
        })
    }

    pub fn server(&self) -> &str {
        self.server.as_str()
    }
    pub fn token(&self) -> &str {
        &self.token
    }
    pub fn me(&self) -> &Me {
        &self.me
    }

    fn request(&self, method: Method, path: &[&str]) -> Result<reqwest::RequestBuilder> {
        Ok(self
            .http
            .request(method, address::endpoint(&self.server, path)?)
            .header(header::AUTHORIZATION, self.authorization.clone()))
    }

    async fn get<T: DeserializeOwned>(&self, path: &[&str]) -> Result<T> {
        body(checked(self.request(Method::GET, path)?.send().await)?).await
    }

    async fn fresh_get<T: DeserializeOwned>(&self, path: &[&str]) -> Result<T> {
        body(checked(
            self.request(Method::GET, path)?
                .header(header::CACHE_CONTROL, "no-cache, no-store")
                .send()
                .await,
        )?)
        .await
    }

    pub async fn teams(&self) -> Result<Vec<Team>> {
        #[derive(Deserialize)]
        struct RawTeam {
            id: String,
            name: String,
            display_name: String,
        }
        let rows: Vec<RawTeam> = self.get(&["users", "me", "teams"]).await?;
        let mut teams: Vec<_> = rows
            .into_iter()
            .map(|row| Team {
                id: row.id,
                name: if row.display_name.is_empty() {
                    row.name
                } else {
                    row.display_name
                },
            })
            .collect();
        teams.sort_unstable_by(|left, right| {
            left.name.to_lowercase().cmp(&right.name.to_lowercase())
        });
        Ok(teams)
    }

    pub async fn rooms(&self, team: &str) -> Result<Vec<Room>> {
        let memberships = ["users", "me", "teams", team, "channels", "members"];
        let (channels, members): (Vec<RawChannel>, Vec<ChannelMember>) = tokio::try_join!(
            self.get(&["users", "me", "channels"]),
            self.get(&memberships),
        )?;
        let channels: Vec<_> = channels
            .into_iter()
            .filter(|channel| {
                channel.delete_at == 0 && (channel.direct() || channel.team_id == team)
            })
            .collect();
        self.resolve_profiles(
            channels
                .iter()
                .filter_map(|row| row.peer(self.me().id.as_str())),
        )
        .await;
        let profiles = self.profiles.read().map_err(|_| Error::InvalidResponse)?;
        let members: HashMap<_, _> = members
            .iter()
            .map(|entry| (entry.channel_id.as_str(), entry))
            .collect();
        let mut rooms: Vec<_> = channels
            .into_iter()
            .map(|row| {
                let peer = row
                    .peer(self.me().id.as_str())
                    .and_then(|id| profiles.names.get(id).map(String::as_str));
                let member = members.get(row.id.as_str()).copied();
                row.into_room(peer, member)
            })
            .collect();
        rooms.sort_unstable_by(|left, right| {
            left.direct
                .cmp(&right.direct)
                .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
        });
        Ok(rooms)
    }

    pub async fn posts(&self, channel: &str) -> Result<Vec<Post>> {
        self.channel_posts(channel, None, 60).await
    }

    /// Reload the current bounded history window from the source of truth.
    /// More than the ordinary live page is only retained if still joined.
    pub async fn history_window(&self, channel: &str, limit: usize) -> Result<Vec<Post>> {
        let posts = self.channel_posts(channel, None, limit).await?;
        self.require_membership(channel).await?;
        Ok(posts)
    }

    /// Fetch one page strictly before the oldest current post ID in the same
    /// collapsed channel timeline, not an offset that shifts on live appends.
    pub async fn older_posts(
        &self,
        channel: &str,
        before: &str,
        limit: usize,
    ) -> Result<Vec<Post>> {
        reactions::validate_post_id(before)?;
        let posts = self.channel_posts(channel, Some(before), limit).await?;
        self.require_membership(channel).await?;
        Ok(posts)
    }

    async fn channel_posts(
        &self,
        channel: &str,
        before: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Post>> {
        if !(1..=180).contains(&limit) {
            return Err(Error::InvalidInput("Invalid history page size."));
        }
        let count = limit.to_string();
        let mut request = self
            .request(Method::GET, &["channels", channel, "posts"])?
            .query(&[("per_page", count.as_str()), ("collapsedThreads", "true")]);
        if let Some(before) = before {
            request = request.query(&[("before", before)]);
        }
        let list: PostList = body(checked(request.send().await)?).await?;
        self.posts_from_list(list, None).await
    }

    pub async fn thread(&self, root: &str) -> Result<Vec<Post>> {
        let list = self.get(&["posts", root, "thread"]).await?;
        self.posts_from_list(list, Some(root)).await
    }

    pub async fn send(
        &self,
        channel: &str,
        root: Option<&str>,
        body_text: &str,
        pending_id: &str,
    ) -> Result<Post> {
        self.send_with_files(channel, root, body_text, pending_id, &[])
            .await
    }

    /// Search recent history for the application's stable post marker after an uncertain send.
    pub async fn recover_send(&self, channel: &str, pending_id: &str) -> Result<Option<Post>> {
        validate_pending(pending_id)?;
        let mut before = None;
        for _ in 0..5 {
            let mut request = self
                .request(Method::GET, &["channels", channel, "posts"])?
                .query(&[("per_page", "60")]);
            if let Some(id) = before.as_deref() {
                request = request.query(&[("before", id)]);
            }
            let list: PostList = body(checked(request.send().await)?).await?;
            if let Some(raw) = list.posts.into_values().find(|post| {
                post.user_id == self.me.id
                    && post.channel_id == channel
                    && post.delete_at == 0
                    && post.pending_id() == Some(pending_id)
            }) {
                return self.post_from_raw(raw).await.map(Some);
            }
            if list.order.len() < 60 {
                break;
            }
            let next = list.order.last().cloned();
            if before == next {
                break;
            }
            before = next;
        }
        Ok(None)
    }

    pub async fn mark_channel_unread_from(&self, post: &str) -> Result<()> {
        checked(
            self.request(
                Method::POST,
                &["users", &self.me().id, "posts", post, "set_unread"],
            )?
            .send()
            .await,
        )?;
        Ok(())
    }

    pub async fn mark_read(&self, channel: &str) -> Result<()> {
        address::endpoint(&self.server, &[channel])?;
        checked(
            self.request(Method::POST, &["channels", "members", "me", "view"])?
                .json(&serde_json::json!({
                    "channel_id": channel,
                    "prev_channel_id": "",
                    "collapsed_threads_supported": true
                }))
                .send()
                .await,
        )?;
        Ok(())
    }

    async fn posts_from_list(&self, list: PostList, root: Option<&str>) -> Result<Vec<Post>> {
        let mut rows = list.posts;
        let mut posts: Vec<_> = list
            .order
            .into_iter()
            .filter_map(|id| rows.remove(&id))
            .filter(|post| {
                post.delete_at == 0 && root.is_none_or(|id| post.id == id || post.root_id == id)
            })
            .collect();
        posts.sort_unstable_by(|left, right| {
            (left.create_at, &left.id).cmp(&(right.create_at, &right.id))
        });
        self.resolve_profiles(posts.iter().map(|post| post.user_id.as_str()))
            .await;
        let profiles = self.profiles.read().map_err(|_| Error::InvalidResponse)?;
        Ok(posts
            .into_iter()
            .map(|raw| raw.to_post(&profiles))
            .collect())
    }

    async fn post_from_raw(&self, raw: RawPost) -> Result<Post> {
        self.resolve_profiles([raw.user_id.as_str()]).await;
        let profiles = self.profiles.read().map_err(|_| Error::InvalidResponse)?;
        Ok(raw.to_post(&profiles))
    }

    async fn resolve_profiles<'a>(&self, ids: impl IntoIterator<Item = &'a str>) {
        let ids: Vec<_> = {
            let Ok(known) = self.profiles.read() else {
                return;
            };
            ids.into_iter()
                .filter(|id| !id.is_empty() && !known.names.contains_key(*id))
                .collect::<HashSet<_>>()
                .into_iter()
                .collect()
        };
        for batch in ids.chunks(100) {
            let Ok(request) = self.request(Method::POST, &["users", "ids"]) else {
                return;
            };
            let Ok(response) = checked(request.json(&batch).send().await) else {
                continue;
            };
            let Ok(users) = body::<Vec<Me>>(response).await else {
                continue;
            };
            let Ok(mut profiles) = self.profiles.write() else {
                return;
            };
            profiles
                .names
                .extend(users.into_iter().map(|user| (user.id, user.username)));
        }
    }
}

fn checked(result: reqwest::Result<Response>) -> Result<Response> {
    let response = result.map_err(|_| Error::Transport)?;
    let status = response.status();
    if status.is_redirection() {
        return Err(Error::Redirect);
    }
    if !status.is_success() {
        return Err(Error::Http(status));
    }
    Ok(response)
}

async fn body<T: DeserializeOwned>(response: Response) -> Result<T> {
    response.json().await.map_err(|error| {
        if error.is_body() || error.is_timeout() {
            Error::Transport
        } else {
            Error::InvalidResponse
        }
    })
}

fn bearer(token: &str) -> Result<HeaderValue> {
    if token.is_empty() || token.len() > 4096 || !token.bytes().all(|byte| byte.is_ascii_graphic())
    {
        return Err(Error::InvalidInput("Enter a valid access token."));
    }
    let mut header = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| Error::InvalidInput("Enter a valid access token."))?;
    header.set_sensitive(true);
    Ok(header)
}

fn login_token(headers: &HeaderMap) -> Option<String> {
    let token = headers
        .get("token")
        .and_then(|value| value.to_str().ok())
        .map(str::trim);
    if let Some(token) = token.filter(|token| !token.is_empty()) {
        return Some(token.to_owned());
    }
    headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter_map(|value| value.split(';').next())
        .find_map(|cookie| cookie.trim().strip_prefix("MMAUTHTOKEN="))
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
}

fn validate_pending(pending_id: &str) -> Result<()> {
    if pending_id.is_empty()
        || pending_id.len() > 120
        || pending_id
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err(Error::InvalidInput("Invalid pending message identifier."));
    }
    Ok(())
}

#[derive(Deserialize)]
struct RawChannel {
    id: String,
    #[serde(default)]
    team_id: String,
    name: String,
    display_name: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    purpose: String,
    #[serde(default)]
    last_post_at: i64,
    #[serde(default)]
    delete_at: i64,
    #[serde(default)]
    group_constrained: Option<bool>,
    #[serde(default)]
    total_msg_count: u64,
    total_msg_count_root: Option<u64>,
}

impl RawChannel {
    fn direct(&self) -> bool {
        matches!(self.kind.as_str(), "D" | "G")
    }
    fn into_room(self, peer: Option<&str>, member: Option<&ChannelMember>) -> Room {
        let (unread, mentions) = member.map_or((0, 0), |member| member.counts(&self));
        let direct = self.direct();
        let name = if let Some(peer) = peer {
            format!("@{peer}")
        } else if !self.display_name.is_empty() {
            self.display_name
        } else {
            match self.kind.as_str() {
                "D" => "Direct message".into(),
                "G" => "Group message".into(),
                _ => self.name,
            }
        };
        let detail = if !self.purpose.is_empty() {
            self.purpose
        } else if self.kind == "P" {
            "Private channel".into()
        } else {
            String::new()
        };
        Room {
            id: self.id,
            name,
            detail,
            direct,
            unread,
            mentions,
            last_post_at: self.last_post_at,
            team_id: self.team_id,
        }
    }

    fn peer(&self, me: &str) -> Option<&str> {
        if self.kind != "D" {
            return None;
        }
        let (first, second) = self.name.split_once("__")?;
        if first == me {
            Some(second)
        } else if second == me {
            Some(first)
        } else {
            None
        }
    }
}

#[derive(Deserialize)]
struct ChannelMember {
    channel_id: String,
    #[serde(default)]
    msg_count: u64,
    #[serde(default)]
    mention_count: u64,
    msg_count_root: Option<u64>,
    mention_count_root: Option<u64>,
    #[serde(default)]
    notify_props: HashMap<String, String>,
}

impl ChannelMember {
    fn counts(&self, channel: &RawChannel) -> (u32, u32) {
        // The channel timeline requests collapsed posts. Match its root
        // counters when present, leaving followed reply mentions to Threads.
        let (total, seen, mentions) = match (channel.total_msg_count_root, self.msg_count_root) {
            (Some(total), Some(seen)) => (total, seen, self.mention_count_root.unwrap_or(0)),
            _ => (channel.total_msg_count, self.msg_count, self.mention_count),
        };
        let mentions_only = self
            .notify_props
            .get("mark_unread")
            .is_some_and(|value| value == "mention");
        let count = if mentions_only {
            mentions
        } else {
            total.saturating_sub(seen).max(mentions)
        };
        (
            u32::try_from(count).unwrap_or(u32::MAX),
            u32::try_from(mentions).unwrap_or(u32::MAX),
        )
    }
}

#[cfg(test)]
mod channel_counter_tests {
    use super::{ChannelMember, RawChannel};
    use serde_json::json;

    #[test]
    fn collapsed_channel_counts_keep_ordinary_unread_separate_from_mentions() {
        let channel: RawChannel = serde_json::from_value(json!({
            "id": "channel", "type": "O", "name": "team", "display_name": "Team",
            "total_msg_count": 44, "total_msg_count_root": 21
        }))
        .unwrap();
        let mut member: ChannelMember = serde_json::from_value(json!({
            "channel_id": "channel", "msg_count": 20, "msg_count_root": 15,
            "mention_count": 8, "mention_count_root": 0
        }))
        .unwrap();

        assert_eq!(member.counts(&channel), (6, 0));
        member.mention_count_root = None;
        assert_eq!(member.counts(&channel), (6, 0));
    }

    #[test]
    fn direct_and_group_rooms_use_the_server_count_with_mentions_only_policy() {
        for kind in ["D", "G"] {
            let channel: RawChannel = serde_json::from_value(json!({
                "id": "conversation", "type": kind, "name": "conversation", "display_name": "",
                "total_msg_count": 52, "total_msg_count_root": 42
            }))
            .unwrap();
            let member: ChannelMember = serde_json::from_value(json!({
                "channel_id": "conversation", "msg_count": 18, "msg_count_root": 15,
                "mention_count": 4, "mention_count_root": 2, "notify_props": {"mark_unread": "mention"}
            }))
            .unwrap();

            let room = channel.into_room(None, Some(&member));
            assert!(room.direct);
            assert_eq!((room.unread, room.mentions), (2, 2));
        }
    }

    #[test]
    fn legacy_counts_handle_a_missing_member_and_saturate() {
        let channel: RawChannel = serde_json::from_value(json!({
            "id": "legacy", "type": "P", "name": "legacy", "display_name": "Legacy",
            "total_msg_count": 10
        }))
        .unwrap();
        let member: ChannelMember = serde_json::from_value(json!({
            "channel_id": "legacy", "msg_count": 11, "mention_count": u64::MAX
        }))
        .unwrap();

        assert_eq!(member.counts(&channel), (u32::MAX, u32::MAX));
        let room = channel.into_room(None, None);
        assert_eq!((room.unread, room.mentions), (0, 0));
        assert_eq!(room.last_post_at, 0);
    }

    #[test]
    fn room_activity_comes_from_last_post_for_channels_and_direct_conversations() {
        for kind in ["O", "P", "D", "G"] {
            let channel: RawChannel = serde_json::from_value(json!({
                "id": "conversation", "type": kind, "name": "room", "display_name": "",
                "last_post_at": 1_800_000_000_123_i64, "last_root_post_at": 1_800_000_000_000_i64,
                "create_at": 1_700_000_000_000_i64, "update_at": 1_800_000_100_000_i64
            }))
            .unwrap();
            assert_eq!(
                channel.into_room(None, None).last_post_at,
                1_800_000_000_123
            );
        }
    }
}

#[derive(Deserialize)]
struct PostList {
    #[serde(default)]
    order: Vec<String>,
    #[serde(default)]
    posts: HashMap<String, RawPost>,
}

#[derive(Deserialize)]
struct RawPost {
    id: String,
    channel_id: String,
    #[serde(default)]
    root_id: String,
    user_id: String,
    message: String,
    create_at: i64,
    #[serde(default)]
    edit_at: i64,
    #[serde(default)]
    is_pinned: bool,
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    delete_at: i64,
    #[serde(default)]
    reply_count: u32,
    pending_post_id: Option<String>,
    #[serde(default)]
    props: serde_json::Value,
    file_ids: Option<Vec<String>>,
    metadata: Option<PostMetadata>,
}

#[derive(Deserialize)]
struct PostMetadata {
    #[serde(flatten)]
    files: files::PostMetadata,
    reactions: Option<Vec<reactions::RawReaction>>,
}

impl RawPost {
    fn pending_id(&self) -> Option<&str> {
        self.props
            .get("postroom_pending_id")
            .and_then(serde_json::Value::as_str)
            .filter(|id| !id.is_empty())
            .or(self.pending_post_id.as_deref())
    }

    fn to_post(self, profiles: &Profiles) -> Post {
        let author = profiles
            .names
            .get(&self.user_id)
            .cloned()
            .unwrap_or_else(|| "Unknown author".to_owned());
        let pending_id = self.pending_id().unwrap_or_default().to_owned();
        let (file_metadata, post_reactions) = self
            .metadata
            .map(|metadata| (Some(metadata.files), metadata.reactions.unwrap_or_default()))
            .unwrap_or_default();
        Post {
            id: self.id,
            channel_id: self.channel_id,
            root_id: self.root_id,
            user_id: self.user_id,
            author,
            body: self.message,
            created_at: self.create_at,
            edited_at: self.edit_at,
            pinned: self.is_pinned,
            system: self.kind.starts_with("system_"),
            reply_count: self.reply_count,
            pending_id,
            files: files::post_files(self.file_ids, file_metadata),
            reactions: reactions::summarize(post_reactions, &profiles.viewer),
        }
    }
}
