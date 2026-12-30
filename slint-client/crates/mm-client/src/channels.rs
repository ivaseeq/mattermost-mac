use super::{Client, Error, Me, RawChannel, Result, Room, body, checked};
use reqwest::{Method, header};
use serde::Deserialize;
use serde_json::json;
use std::collections::{BTreeSet, HashMap, HashSet};

mod edit;
mod posting;
pub use edit::{ChannelEdit, ChannelText, CheckedChannelEdit};
pub use posting::{ChannelPostingAccess, PostingAccess, PostingRestriction, PostingUnknown};

const DIRECTORY_PAGE: usize = 60;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChannelVisibility {
    Public,
    Private,
}

#[derive(Deserialize)]
struct ChannelMetadata {
    #[serde(flatten)]
    channel: RawChannel,
    #[serde(default)]
    header: String,
}

impl ChannelMetadata {
    fn visibility(&self, team: &str, channel: &str) -> Result<ChannelVisibility> {
        if self.channel.id != channel || self.channel.team_id != team || self.channel.delete_at != 0
        {
            return Err(Error::InvalidResponse);
        }
        match self.channel.kind.as_str() {
            "O" => Ok(ChannelVisibility::Public),
            "P" => Ok(ChannelVisibility::Private),
            _ => Err(Error::InvalidResponse),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChannelPage {
    pub rooms: Vec<Room>,
    pub more: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RosterPage {
    pub members: Vec<RosterMember>,
    pub more: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RosterMember {
    pub user: Me,
    pub admin: bool,
    pub guest: bool,
    pub bot: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ChannelMemberPermissions {
    pub manage_members: bool,
    pub manage_roles: bool,
    group_constrained: bool,
}

impl ChannelMemberPermissions {
    pub fn can_remove(self, member: &RosterMember) -> bool {
        self.manage_members && (!self.group_constrained || member.bot)
    }
}

#[derive(Deserialize)]
struct Profile {
    #[serde(flatten)]
    user: Me,
    #[serde(default)]
    is_bot: bool,
}

#[derive(Deserialize)]
struct RoleNames {
    #[serde(default)]
    roles: String,
}

#[derive(Deserialize)]
struct RolePermissions {
    name: String,
    permissions: Option<Vec<String>>,
    #[serde(default)]
    delete_at: i64,
}

fn member_permissions(
    channel: &RawChannel,
    system_roles: &str,
    roles: &[RolePermissions],
) -> ChannelMemberPermissions {
    let management = match channel.kind.as_str() {
        "O" => "manage_public_channel_members",
        "P" => "manage_private_channel_members",
        _ => return ChannelMemberPermissions::default(),
    };
    let grants = |role: &RolePermissions, permission: &str| {
        role.delete_at == 0
            && role
                .permissions
                .iter()
                .flatten()
                .any(|name| name == permission)
    };
    let manage_system = roles.iter().any(|role| {
        system_roles
            .split_whitespace()
            .any(|name| name == role.name)
            && grants(role, "manage_system")
    });
    ChannelMemberPermissions {
        manage_members: manage_system || roles.iter().any(|role| grants(role, management)),
        manage_roles: manage_system
            || roles
                .iter()
                .any(|role| grants(role, "manage_channel_roles")),
        group_constrained: channel.group_constrained.unwrap_or_default(),
    }
}

#[derive(Deserialize)]
struct Membership {
    channel_id: String,
    user_id: String,
    #[serde(default)]
    scheme_admin: bool,
    #[serde(default)]
    scheme_guest: bool,
    #[serde(default)]
    roles: String,
    #[serde(default)]
    notify_props: serde_json::Value,
}

impl Membership {
    fn muted(&self) -> Option<bool> {
        match self
            .notify_props
            .get("mark_unread")
            .and_then(serde_json::Value::as_str)
        {
            Some("mention") => Some(true),
            Some("all") => Some(false),
            _ => None,
        }
    }
}

impl Client {
    /// `None` means the fresh self-membership GET returned 404.
    pub async fn channel_info(
        &self,
        team: &str,
        channel: &str,
    ) -> Result<Option<(String, String, String, ChannelVisibility, Option<bool>)>> {
        let info: ChannelMetadata = self.fresh_get(&["channels", channel]).await?;
        let visibility = info.visibility(team, channel)?;
        self.require_channel_content(channel).await?;
        // A discoverable public channel must still belong to this account's directory.
        let Some(member) = self.channel_notify_membership(channel).await? else {
            return Ok(None);
        };
        let name = if info.channel.display_name.is_empty() {
            info.channel.name
        } else {
            info.channel.display_name
        };
        Ok(Some((
            name,
            info.header,
            info.channel.purpose,
            visibility,
            member.muted(),
        )))
    }

    async fn require_channel_content(&self, channel: &str) -> Result<()> {
        // The metadata endpoint can allow discovery without content access.
        // Check the actual content route with one result and discard the response body.
        let response = checked(
            self.request(Method::GET, &["channels", channel, "posts"])?
                .query(&[("per_page", "1"), ("skipFetchThreads", "true")])
                .header(header::CACHE_CONTROL, "no-cache, no-store")
                .send()
                .await,
        )?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(Error::InvalidResponse);
        }
        Ok(())
    }

    async fn own_membership(&self, channel: &str) -> Result<Membership> {
        let user = &self.me().id;
        let member: Membership = self
            .fresh_get(&["channels", channel, "members", user])
            .await?;
        if member.channel_id != channel || member.user_id != *user {
            return Err(Error::InvalidResponse);
        }
        Ok(member)
    }

    /// Observe a missing self-membership on this client clone. Only the exact
    /// channel-member proof can signal a denial. Missing posts and files cannot.
    pub fn on_missing_membership(mut self, report: impl Fn(&str) + Send + Sync + 'static) -> Self {
        self.missing_membership = Some(std::sync::Arc::new(report));
        self
    }

    /// Require a fresh, exact membership for this session before exposing channel data.
    pub async fn require_membership(&self, channel: &str) -> Result<()> {
        let result = self.own_membership(channel).await.map(|_| ());
        if matches!(&result, Err(error) if error.status() == Some(404))
            && let Some(report) = &self.missing_membership
        {
            report(channel);
        }
        result
    }

    async fn channel_notify_membership(&self, channel: &str) -> Result<Option<Membership>> {
        match self.own_membership(channel).await {
            Err(error) if error.status() == Some(404) => Ok(None),
            result => result.map(Some),
        }
    }

    /// `None` means the self-membership GET returned 404 before or after the update.
    pub async fn set_channel_muted(&self, channel: &str, muted: bool) -> Result<Option<bool>> {
        let Some(member) = self.channel_notify_membership(channel).await? else {
            return Ok(None);
        };
        let current = member.muted().ok_or(Error::InvalidResponse)?;
        if current == muted {
            return Ok(Some(current));
        }
        let user = &self.me().id;
        let mark_unread = if muted { "mention" } else { "all" };
        #[derive(Deserialize)]
        struct Ack {
            status: String,
        }
        // Mattermost merges the supplied keys; sending a full member map
        // could overwrite an independent preference set in another client.
        let ack: Ack = body(checked(
            self.request(
                Method::PUT,
                &["channels", channel, "members", user, "notify_props"],
            )?
            .json(&json!({ "mark_unread": mark_unread }))
            .send()
            .await,
        )?)
        .await?;
        if ack.status != "OK" {
            return Err(Error::InvalidResponse);
        }
        let Some(member) = self.channel_notify_membership(channel).await? else {
            return Ok(None);
        };
        if member.muted() != Some(muted) {
            return Err(Error::InvalidResponse);
        }
        Ok(Some(muted))
    }

    pub async fn public_channels(
        &self,
        team: &str,
        term: &str,
        page: usize,
    ) -> Result<ChannelPage> {
        let term = term.trim();
        let channels: Vec<RawChannel> = if term.is_empty() {
            body(checked(
                self.request(Method::GET, &["teams", team, "channels"])?
                    .query(&[("page", page), ("per_page", DIRECTORY_PAGE)])
                    .send()
                    .await,
            )?)
            .await?
        } else {
            body(checked(
                self.request(Method::POST, &["teams", team, "channels", "search"])?
                    .json(&json!({ "term": term }))
                    .send()
                    .await,
            )?)
            .await?
        };
        let more = term.is_empty() && channels.len() == DIRECTORY_PAGE;
        let rooms = channels
            .into_iter()
            .filter(|row| row.team_id == team && row.kind == "O" && row.delete_at == 0)
            .map(|row| row.into_room(None, None))
            .collect();
        Ok(ChannelPage { rooms, more })
    }

    pub async fn create_channel(
        &self,
        team: &str,
        display_name: &str,
        name: &str,
        visibility: ChannelVisibility,
    ) -> Result<Room> {
        let display_name = display_name.trim();
        let name = name.trim();
        if display_name.is_empty() || display_name.chars().count() > 64 {
            return Err(Error::InvalidInput(
                "Enter a channel name of 1 to 64 characters.",
            ));
        }
        if !(2..=64).contains(&name.len())
            || !name.as_bytes()[0].is_ascii_alphanumeric()
            || !name
                .bytes()
                .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'))
        {
            return Err(Error::InvalidInput(
                "Use 2 to 64 lowercase letters, numbers, hyphens or underscores for the channel URL. Start with a letter or number.",
            ));
        }
        let kind = match visibility {
            ChannelVisibility::Public => "O",
            ChannelVisibility::Private => "P",
        };
        let row: RawChannel = body(checked(
            self.request(Method::POST, &["channels"])?
                .json(&json!({"team_id": team, "display_name": display_name, "name": name, "type": kind}))
                .send().await,
        )?).await?;
        if row.team_id != team || row.kind != kind || row.delete_at != 0 {
            return Err(Error::InvalidResponse);
        }
        Ok(row.into_room(None, None))
    }

    pub async fn add_channel_member(&self, channel: &str, user: &str) -> Result<()> {
        let response = self
            .request(Method::POST, &["channels", channel, "members"])?
            .json(&json!({ "user_id": user }))
            .send()
            .await;
        let result = match checked(response) {
            Ok(response) => body(response).await,
            Err(error) => Err(error),
        };
        let membership: Membership = match result {
            Ok(member) => member,
            Err(error) if error.may_have_sent() => self
                .get(&["channels", channel, "members", user])
                .await
                .map_err(|_| error)?,
            Err(error) => return Err(error),
        };
        if membership.channel_id != channel || membership.user_id != user {
            return Err(Error::InvalidResponse);
        }
        Ok(())
    }

    pub async fn remove_channel_member(&self, channel: &str, user: &str) -> Result<()> {
        checked(
            self.request(Method::DELETE, &["channels", channel, "members", user])?
                .send()
                .await,
        )?;
        Ok(())
    }

    pub async fn set_channel_admin(&self, channel: &str, user: &str, admin: bool) -> Result<()> {
        checked(
            self.request(
                Method::PUT,
                &["channels", channel, "members", user, "schemeRoles"],
            )?
            .json(&json!({ "scheme_admin": admin, "scheme_user": true }))
            .send()
            .await,
        )?;
        Ok(())
    }

    pub async fn channel_member_permissions(
        &self,
        team: &str,
        channel: &str,
    ) -> Result<ChannelMemberPermissions> {
        let me = self.me.id.as_str();
        let room_path = ["channels", channel];
        let member_path = ["channels", channel, "members", me];
        let team_member_path = ["teams", team, "members", me];
        let (room, member, account, team_member): (RawChannel, Membership, RoleNames, RoleNames) =
            tokio::try_join!(
                self.get(&room_path),
                self.get(&member_path),
                self.get(&["users", "me"]),
                self.get(&team_member_path),
            )?;
        if room.id != channel
            || room.team_id != team
            || room.delete_at != 0
            || member.channel_id != channel
            || member.user_id != me
        {
            return Err(Error::InvalidResponse);
        }
        let names: BTreeSet<_> = account
            .roles
            .split_whitespace()
            .chain(team_member.roles.split_whitespace())
            .chain(member.roles.split_whitespace())
            .collect();
        if names.is_empty() {
            return Ok(ChannelMemberPermissions::default());
        }
        let roles: Vec<RolePermissions> = body(checked(
            self.request(Method::POST, &["roles", "names"])?
                .json(&names)
                .send()
                .await,
        )?)
        .await?;
        if roles.iter().any(|role| !names.contains(role.name.as_str())) {
            return Err(Error::InvalidResponse);
        }
        Ok(member_permissions(&room, &account.roles, &roles))
    }

    pub async fn search_people(
        &self,
        term: &str,
        team: Option<&str>,
        outside_channel: Option<&str>,
    ) -> Result<Vec<Me>> {
        Ok(self
            .search_users(term, team, None, outside_channel)
            .await?
            .into_iter()
            .map(|profile| profile.user)
            .filter(|user| user.id != self.me.id)
            .collect())
    }

    pub async fn channel_roster(
        &self,
        channel: &str,
        term: &str,
        page: usize,
    ) -> Result<RosterPage> {
        let term = term.trim();
        let users: Vec<Profile> = if term.is_empty() {
            body(checked(
                self.request(Method::GET, &["users"])?
                    .query(&[("in_channel", channel)])
                    .query(&[("page", page), ("per_page", DIRECTORY_PAGE)])
                    .send()
                    .await,
            )?)
            .await?
        } else {
            self.search_users(term, None, Some(channel), None).await?
        };
        let more = term.is_empty() && users.len() == DIRECTORY_PAGE;
        if users.is_empty() {
            return Ok(RosterPage {
                members: Vec::new(),
                more,
            });
        }
        let ids: Vec<_> = users.iter().map(|profile| &profile.user.id).collect();
        let memberships: Vec<Membership> = body(checked(
            self.request(Method::POST, &["channels", channel, "members", "ids"])?
                .json(&ids)
                .send()
                .await,
        )?)
        .await?;
        let memberships: HashMap<_, _> = memberships
            .iter()
            .filter(|member| member.channel_id == channel)
            .map(|member| (&member.user_id, member))
            .collect();
        let members = users
            .into_iter()
            .filter_map(|profile| {
                let membership = memberships.get(&profile.user.id)?;
                Some(RosterMember {
                    user: profile.user,
                    bot: profile.is_bot,
                    admin: membership.scheme_admin
                        || membership
                            .roles
                            .split_whitespace()
                            .any(|role| role == "channel_admin"),
                    guest: membership.scheme_guest
                        || membership
                            .roles
                            .split_whitespace()
                            .any(|role| role == "channel_guest"),
                })
            })
            .collect();
        Ok(RosterPage { members, more })
    }

    async fn search_users(
        &self,
        term: &str,
        team: Option<&str>,
        in_channel: Option<&str>,
        outside_channel: Option<&str>,
    ) -> Result<Vec<Profile>> {
        let term = term.trim();
        if term.is_empty() {
            return Ok(Vec::new());
        }
        let mut query = json!({ "term": term, "limit": DIRECTORY_PAGE, "allow_inactive": false });
        for (key, value) in [
            ("team_id", team),
            ("in_channel_id", in_channel),
            ("not_in_channel_id", outside_channel),
        ] {
            if let Some(value) = value {
                query[key] = json!(value);
            }
        }
        body(checked(
            self.request(Method::POST, &["users", "search"])?
                .json(&query)
                .send()
                .await,
        )?)
        .await
    }

    pub async fn create_conversation(&self, peers: &[String]) -> Result<Room> {
        let unique: HashSet<_> = peers.iter().collect();
        if peers.is_empty()
            || peers.len() > 7
            || unique.len() != peers.len()
            || peers
                .iter()
                .any(|peer| peer.is_empty() || peer == &self.me.id)
        {
            return Err(Error::InvalidInput("Select 1 to 7 different people."));
        }
        let (route, kind) = if peers.len() == 1 {
            ("direct", "D")
        } else {
            ("group", "G")
        };
        let ids: Vec<_> = std::iter::once(&self.me.id).chain(peers).collect();
        let row: RawChannel = body(checked(
            self.request(Method::POST, &["channels", route])?
                .json(&ids)
                .send()
                .await,
        )?)
        .await?;
        if row.kind != kind || !row.team_id.is_empty() || row.delete_at != 0 {
            return Err(Error::InvalidResponse);
        }
        let peer = row.peer(&self.me.id);
        self.resolve_profiles(peer).await;
        let profiles = self.profiles.read().map_err(|_| Error::InvalidResponse)?;
        let peer_name = peer.and_then(|id| profiles.names.get(id).map(String::as_str));
        Ok(row.into_room(peer_name, None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_is_bound_to_the_active_team_channel_and_visibility() {
        let mut info: ChannelMetadata = serde_json::from_value(json!({
            "id": "channel", "team_id": "team", "name": "test", "display_name": "Test",
            "type": "P", "header": "Сводка\n  команды", "purpose": "Full\n  description"
        }))
        .unwrap();
        assert_eq!(
            info.visibility("team", "channel"),
            Ok(ChannelVisibility::Private)
        );
        assert_eq!(info.header, "Сводка\n  команды");
        assert_eq!(info.channel.purpose, "Full\n  description");
        assert!(info.visibility("other-team", "channel").is_err());
        assert!(info.visibility("team", "other-channel").is_err());
        info.channel.kind = "O".into();
        assert_eq!(
            info.visibility("team", "channel"),
            Ok(ChannelVisibility::Public)
        );
        for kind in ["D", "G", "unknown"] {
            info.channel.kind = kind.into();
            assert!(info.visibility("team", "channel").is_err());
        }
        info.channel.kind = "O".into();
        info.channel.delete_at = 42;
        assert!(info.visibility("team", "channel").is_err());
    }

    #[tokio::test]
    async fn channel_info_requires_content_access_and_current_membership() {
        use std::time::Duration;
        use tokio::{
            io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
            net::TcpListener,
            time::timeout,
        };

        timeout(Duration::from_secs(5), async {
            for (content, member) in [("200 OK", "200 OK"), ("403 Forbidden", "200 OK"), ("200 OK", "404 Not Found")] {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let address = format!("http://{}", listener.local_addr().unwrap());
                let fixture = tokio::spawn(async move {
                    let steps = [
                        ("GET /api/v4/users/me", "200 OK", r#"{"id":"reader","username":"fixture"}"#),
                        ("GET /api/v4/channels/room", "200 OK",
                            r#"{"id":"room","team_id":"team","type":"P","name":"fixture","display_name":"Fixture","header":"Heading","purpose":"Description"}"#),
                        ("GET /api/v4/channels/room/posts?per_page=1&skipFetchThreads=true", content, "{}"),
                        ("GET /api/v4/channels/room/members/reader", member, r#"{"channel_id":"room","user_id":"reader"}"#),
                    ];
                    for (path, status, response) in steps {
                        let (stream, _) = listener.accept().await.unwrap();
                        let mut stream = BufReader::new(stream);
                        let mut line = String::new();
                        stream.read_line(&mut line).await.unwrap();
                        assert_eq!(line.trim_end(), format!("{path} HTTP/1.1"));
                        loop {
                            line.clear();
                            assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
                            if line == "\r\n" {
                                break;
                            }
                        }
                        let response = format!(
                            "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{response}",
                            response.len()
                        );
                        stream.write_all(response.as_bytes()).await.unwrap();
                        if status != "200 OK" {
                            break;
                        }
                    }
                });
                let client = Client::resume(&address, "fixture-token").await.unwrap();
                let result = client.channel_info("team", "room").await;
                match (content, member) {
                    ("403 Forbidden", _) => assert_eq!(result.unwrap_err().status(), Some(403)),
                    (_, "404 Not Found") => assert_eq!(result.unwrap(), None),
                    _ => assert_eq!(result.unwrap(), Some((
                        "Fixture".into(), "Heading".into(), "Description".into(), ChannelVisibility::Private, None
                    ))),
                }
                fixture.await.unwrap();
            }
        }).await.unwrap();
    }

    #[tokio::test]
    async fn membership_checks_bind_the_fresh_response_to_both_user_and_channel() {
        use std::time::Duration;
        use tokio::{
            io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
            net::TcpListener,
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = format!("http://{}/", server.local_addr().unwrap());
            let server = &server;
            let reply = |expected: &'static str, payload: &'static str| async move {
                let (stream, _) = server.accept().await.unwrap();
                let mut conn = BufReader::new(stream);
                let mut line = String::new();
                conn.read_line(&mut line).await.unwrap();
                assert_eq!(line.trim_end(), expected);
                let mut fresh = false;
                loop {
                    line.clear();
                    assert!(conn.read_line(&mut line).await.unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    fresh |= line.trim().eq_ignore_ascii_case("cache-control: no-cache, no-store");
                }
                conn.write_all(format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{payload}",
                    payload.len()
                ).as_bytes()).await.unwrap();
                fresh
            };
            let (client, _) = tokio::join!(Client::resume(&address, "test"), reply(
                "GET /api/v4/users/me HTTP/1.1", r#"{"id":"reader","username":"fixture"}"#,
            ));
            let client = client.unwrap();
            for (body, expected) in [
                (r#"{"channel_id":"room","user_id":"another"}"#, Err(Error::InvalidResponse)),
                (r#"{"channel_id":"room"}"#, Err(Error::InvalidResponse)),
                (r#"{"channel_id":"different","user_id":"reader"}"#, Err(Error::InvalidResponse)),
                (r#"{"channel_id":"room","user_id":"reader"}"#, Ok(())),
            ] {
                let (result, fresh) = tokio::join!(
                    client.require_membership("room"),
                    reply("GET /api/v4/channels/room/members/reader HTTP/1.1", body),
                );
                assert_eq!(result, expected, "membership response {body}");
                assert!(fresh);
            }
        }).await.unwrap();
    }

    #[tokio::test]
    async fn channel_mute_patches_one_preference_and_requires_current_self_membership() {
        use serde_json::Value;
        use std::time::Duration;
        use tokio::{
            io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
            net::TcpListener,
            time::timeout,
        };

        let member = |room: &str, user: &str, mark_unread: &str| {
            json!({
                "channel_id": room, "user_id": user,
                "notify_props": {
                    "mark_unread": mark_unread, "desktop": "mention", "push": "none",
                    "ignore_channel_mentions": "on", "plugin_value": "keep"
                }
            })
        };
        let get = "GET /api/v4/channels/room/members/reader HTTP/1.1";
        let put = "PUT /api/v4/channels/room/members/reader/notify_props HTTP/1.1";
        let ok = "200 OK";
        let invalid = Err(Error::InvalidResponse);
        timeout(Duration::from_secs(8), async {
            for (muted, initial_status, initial, update, readback, expected) in [
                (true, ok, member("room", "reader", "all"), Some((ok, json!({"status":"OK"}))),
                    Some(member("room", "reader", "mention")), Ok(Some(true))),
                (false, ok, member("room", "reader", "mention"), Some((ok, json!({"status":"OK"}))),
                    Some(member("room", "reader", "all")), Ok(Some(false))),
                (true, ok, member("room", "reader", "mention"), None, None, Ok(Some(true))),
                (true, "404 Not Found", json!({}), None, None, Ok(None)),
                (true, "403 Forbidden", json!({}), None, None,
                    Err(Error::Http(reqwest::StatusCode::FORBIDDEN))),
                (true, ok, member("room", "other-user", "all"), None, None, invalid),
                (true, ok, member("room", "reader", "unrecognized"), None, None, invalid),
                (true, ok, member("room", "reader", "all"), Some(("403 Forbidden", json!({}))),
                    None, Err(Error::Http(reqwest::StatusCode::FORBIDDEN))),
                (true, ok, member("room", "reader", "all"), Some(("404 Not Found", json!({}))),
                    None, Err(Error::Http(reqwest::StatusCode::NOT_FOUND))),
                (true, ok, member("room", "reader", "all"), Some((ok, json!({"status":"FAIL"}))),
                    None, invalid),
                (true, ok, member("room", "reader", "all"), Some((ok, json!({"status":"OK"}))),
                    Some(member("other-room", "reader", "mention")), invalid),
                (true, ok, member("room", "reader", "all"), Some((ok, json!({"status":"OK"}))),
                    Some(member("room", "reader", "all")), invalid),
            ] {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let address = format!("http://{}", listener.local_addr().unwrap());
                let fixture = tokio::spawn(async move {
                    let mut steps = vec![
                        ("GET /api/v4/users/me HTTP/1.1", ok, json!({"id":"reader","username":"fixture"})),
                        (get, initial_status, initial),
                    ];
                    if let Some((status, reply)) = update {
                        steps.push((put, status, reply));
                    }
                    if let Some(reply) = readback {
                        steps.push((get, ok, reply));
                    }
                    for (path, status, reply) in steps {
                        let (stream, _) = listener.accept().await.unwrap();
                        let mut stream = BufReader::new(stream);
                        let mut line = String::new();
                        stream.read_line(&mut line).await.unwrap();
                        assert_eq!(line.trim_end(), path);
                        let mut length = 0;
                        let mut fresh = false;
                        loop {
                            line.clear();
                            assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
                            if line == "\r\n" { break; }
                            let header = line.trim().to_ascii_lowercase();
                            if let Some(value) = header.strip_prefix("content-length:") {
                                length = value.trim().parse().unwrap();
                            }
                            fresh |= header == "cache-control: no-cache, no-store";
                        }
                        let mut bytes = vec![0; length];
                        stream.read_exact(&mut bytes).await.unwrap();
                        if path == put {
                            let setting = if muted { "mention" } else { "all" };
                            assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(),
                                json!({"mark_unread": setting}));
                        } else if path == get {
                            assert!(fresh);
                            assert!(bytes.is_empty());
                        }
                        let reply = reply.to_string();
                        stream.write_all(format!(
                            "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{reply}",
                            reply.len()
                        ).as_bytes()).await.unwrap();
                    }
                });
                let client = Client::resume(&address, "fixture-token").await.unwrap();
                assert_eq!(client.set_channel_muted("room", muted).await, expected);
                fixture.await.unwrap();
            }
        }).await.unwrap();
    }

    fn channel(kind: &str, constrained: bool) -> RawChannel {
        serde_json::from_value(json!({
            "id": "channel", "name": "test", "display_name": "Test",
            "type": kind, "group_constrained": constrained
        }))
        .unwrap()
    }

    fn role(name: &str, permission: &str) -> RolePermissions {
        RolePermissions {
            name: name.into(),
            permissions: Some(vec![permission.into()]),
            delete_at: 0,
        }
    }

    #[test]
    fn uses_grants_even_for_custom_roles_and_distinguishes_membership_from_role_management() {
        let roles = [
            role("custom_member_manager", "manage_private_channel_members"),
            role("custom_role_manager", "manage_channel_roles"),
        ];
        let public = member_permissions(&channel("O", false), "", &roles);
        assert!(!public.manage_members && public.manage_roles);
        let private = member_permissions(&channel("P", false), "", &roles[..1]);
        assert!(private.manage_members && !private.manage_roles);
        let direct = member_permissions(&channel("D", false), "", &roles);
        assert_eq!(direct, ChannelMemberPermissions::default());
    }

    #[test]
    fn system_bypass_requires_a_current_system_grant_and_group_removal_preserves_bots() {
        let mut roles = [role("custom", "manage_system")];
        let private = channel("P", true);
        assert!(!member_permissions(&private, "", &roles).manage_members);

        let permissions = member_permissions(&private, "custom", &roles);
        assert!(permissions.manage_roles && permissions.manage_members);
        let mut member = RosterMember {
            user: Me {
                id: "user".into(),
                username: "fixture".into(),
            },
            admin: false,
            guest: false,
            bot: false,
        };
        assert!(!permissions.can_remove(&member));
        member.bot = true;
        assert!(permissions.can_remove(&member));
        roles[0].delete_at = 1;
        assert!(!member_permissions(&private, "custom", &roles).manage_roles);
    }
}
