use super::{Client, Error, Me, RawChannel, Result, Room, body, checked};
use reqwest::Method;
use serde::Deserialize;
use serde_json::json;
use std::collections::{BTreeSet, HashMap, HashSet};

const DIRECTORY_PAGE: usize = 60;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChannelVisibility {
    Public,
    Private,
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
}

impl Client {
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
