//! Stock Mattermost 12.0.1 posting preflight for an already opened O/P channel.
//! Keep the server as the authority on the actual create-post request.
//! The role calculation follows api4/post_utils.go and app/authorization.go.

use crate::{Client, Error, Result, body, checked};
use reqwest::{Method, StatusCode, header};
use serde::{Deserialize, Deserializer};
use std::collections::{BTreeSet, HashMap};

#[cfg(test)]
mod tests;

const MAX_ROLE_NAMES: usize = 100;
const MISSING_CHANNEL_MEMBER: &str = "app.channel.get_member.missing.app_error";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PostingRestriction {
    ArchivedChannel,
    NoRoleGrant,
    InvalidReplyRoot,
    BurnOnReadRoot,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PostingUnknown {
    UnsupportedChannel,
    Unavailable(Error),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PostingAccess {
    /// The checked role and destination rules permit an ordinary text post.
    Allowed,
    /// A restriction present in the checked data. Reading is independently authorized.
    ReadOnly(PostingRestriction),
    /// The server can still decide the ordinary send path.
    Unknown(PostingUnknown),
    /// The exact own-member endpoint returned the stock missing-member error.
    MembershipMissing,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChannelPostingAccess {
    pub top_level: PostingAccess,
    /// Set only when a visible thread root was supplied.
    pub reply: Option<PostingAccess>,
}

#[derive(Deserialize)]
struct PostingChannel {
    id: String,
    team_id: String,
    #[serde(rename = "type")]
    kind: String,
    delete_at: i64,
}

#[derive(Deserialize)]
struct OwnMember {
    channel_id: String,
    user_id: String,
    // Stock ChannelMember.Roles includes the effective scheme roles.
    roles: Option<String>,
}

#[derive(Deserialize)]
struct Account {
    id: String,
    roles: String,
}

#[derive(Deserialize)]
struct TeamMember {
    team_id: String,
    user_id: String,
    roles: String,
    delete_at: i64,
}

#[derive(Deserialize)]
struct Role {
    name: String,
    #[serde(deserialize_with = "role_permissions")]
    permissions: Vec<String>,
    delete_at: i64,
}

fn role_permissions<'de, D: Deserializer<'de>>(
    data: D,
) -> std::result::Result<Vec<String>, D::Error> {
    // A serialized nil slice grants nothing. A missing field is malformed.
    Ok(Option::<Vec<String>>::deserialize(data)?.unwrap_or_default())
}

#[derive(Deserialize)]
struct ReplyRoot {
    id: String,
    channel_id: String,
    root_id: String,
    delete_at: i64,
    #[serde(rename = "type")]
    kind: String,
}

fn unknown(error: Error) -> PostingAccess {
    PostingAccess::Unknown(PostingUnknown::Unavailable(error))
}

fn reply_access(root: ReplyRoot, expected_id: &str, channel: &str) -> PostingAccess {
    if root.id != expected_id {
        return unknown(Error::InvalidResponse);
    }
    if root.channel_id != channel || !root.root_id.is_empty() || root.delete_at != 0 {
        return PostingAccess::ReadOnly(PostingRestriction::InvalidReplyRoot);
    }
    if root.kind == "burn_on_read" {
        return PostingAccess::ReadOnly(PostingRestriction::BurnOnReadRoot);
    }
    PostingAccess::Allowed
}

struct Assignments<'a> {
    system: &'a str,
    team: &'a str,
    channel: &'a str,
}

impl Assignments<'_> {
    fn names(&self) -> BTreeSet<&str> {
        self.system
            .split_whitespace()
            .chain(self.team.split_whitespace())
            .chain(self.channel.split_whitespace())
            .collect()
    }

    fn grants_create_post(&self, public: bool, definitions: &[Role]) -> Result<bool> {
        let names = self.names();
        let mut roles = HashMap::with_capacity(names.len());
        for role in definitions {
            if !names.contains(role.name.as_str())
                || roles.insert(role.name.as_str(), role).is_some()
            {
                return Err(Error::InvalidResponse);
            }
        }
        if roles.len() != names.len() {
            return Err(Error::InvalidResponse);
        }

        let grants = |assigned: &str, permission: &str| {
            assigned.split_whitespace().any(|name| {
                let role = roles[name];
                role.delete_at == 0 && role.permissions.iter().any(|id| id == permission)
            })
        };

        // SessionHasPermissionToChannel checks the channel roles, the system
        // manage_system override, and then team and system role grants.
        Ok(grants(self.channel, "create_post")
            || grants(self.system, "manage_system")
            || grants(self.team, "create_post")
            || grants(self.system, "create_post")
            // The API's public-channel exception is team-scoped, so the
            // public permission in a channel-only role cannot grant it.
            || (public
                && (grants(self.team, "create_post_public")
                    || grants(self.system, "create_post_public"))))
    }
}

impl Client {
    /// A bounded preflight for a currently opened public or private channel.
    /// Supply `visible_reply_root` only for the open thread: GET /posts/{id}
    /// is a normal read and may be counted by the server as post delivery.
    ///
    /// Apply this snapshot only to its original authenticated session, team,
    /// channel and root. Allow the regular send path on `Unknown`. Permission
    /// changes, plugins, payload checks and access policies can still affect
    /// the real send. This API performs no send or privileged lookup.
    pub async fn channel_posting_access(
        &self,
        team: &str,
        channel: &str,
        visible_reply_root: Option<&str>,
    ) -> ChannelPostingAccess {
        let top_level = match self.read_posting_access(team, channel).await {
            Ok(access) => access,
            Err(error) => unknown(error),
        };
        let reply = match visible_reply_root {
            Some(root) if top_level == PostingAccess::Allowed => {
                Some(match crate::reactions::validate_post_id(root) {
                    Ok(()) => match self.fresh_get(&["posts", root]).await {
                        Ok(post) => reply_access(post, root, channel),
                        // A hidden or unavailable post need not be deleted.
                        Err(error) => unknown(error),
                    },
                    Err(error) => unknown(error),
                })
            }
            Some(_) => Some(top_level),
            None => None,
        };
        ChannelPostingAccess { top_level, reply }
    }

    async fn read_posting_access(&self, team: &str, channel: &str) -> Result<PostingAccess> {
        if team.is_empty() || channel.is_empty() {
            return Err(Error::InvalidInput(
                "Select a channel to check posting access.",
            ));
        }
        let metadata: PostingChannel = self.fresh_get(&["channels", channel]).await?;
        if metadata.id != channel || metadata.team_id != team {
            return Err(Error::InvalidResponse);
        }
        let public = match metadata.kind.as_str() {
            "O" => true,
            "P" => false,
            _ => return Ok(PostingAccess::Unknown(PostingUnknown::UnsupportedChannel)),
        };

        let Some(member) = self.posting_member(channel).await? else {
            return Ok(PostingAccess::MembershipMissing);
        };
        if metadata.delete_at != 0 {
            return Ok(PostingAccess::ReadOnly(PostingRestriction::ArchivedChannel));
        }

        let channel_roles = member.roles.as_deref().ok_or(Error::InvalidResponse)?;
        let me = self.me().id.as_str();
        let team_path = ["teams", team, "members", me];
        let (account, team_member): (Account, TeamMember) =
            tokio::try_join!(self.fresh_get(&["users", "me"]), self.fresh_get(&team_path),)?;
        if account.id != me
            || team_member.user_id != me
            || team_member.team_id != team
            || team_member.delete_at != 0
        {
            return Err(Error::InvalidResponse);
        }

        let assigned = Assignments {
            channel: channel_roles,
            team: &team_member.roles,
            system: &account.roles,
        };
        let names = assigned.names();
        if names.len() > MAX_ROLE_NAMES {
            return Err(Error::InvalidResponse);
        }
        let roles: Vec<Role> = if names.is_empty() {
            Vec::new()
        } else {
            // POST /roles/names is the stock authenticated batch read.
            body(checked(
                self.request(Method::POST, &["roles", "names"])?
                    .header(header::CACHE_CONTROL, "no-cache, no-store")
                    .json(&names)
                    .send()
                    .await,
            )?)
            .await?
        };
        Ok(if assigned.grants_create_post(public, &roles)? {
            PostingAccess::Allowed
        } else {
            PostingAccess::ReadOnly(PostingRestriction::NoRoleGrant)
        })
    }

    async fn posting_member(&self, channel: &str) -> Result<Option<OwnMember>> {
        let me = self.me().id.as_str();
        let response = self
            .request(Method::GET, &["channels", channel, "members", me])?
            .header(header::CACHE_CONTROL, "no-cache, no-store")
            .send()
            .await;
        let response = match response {
            Ok(response) if response.status() == StatusCode::NOT_FOUND => {
                #[derive(Deserialize)]
                struct MissingMember {
                    id: String,
                }
                // A proxy or different server version can produce its own 404.
                return match body::<MissingMember>(response).await {
                    Ok(error) if error.id == MISSING_CHANNEL_MEMBER => Ok(None),
                    _ => Err(Error::Http(StatusCode::NOT_FOUND)),
                };
            }
            response => checked(response)?,
        };
        let member: OwnMember = body(response).await?;
        if member.user_id != me || member.channel_id != channel {
            return Err(Error::InvalidResponse);
        }
        Ok(Some(member))
    }
}
