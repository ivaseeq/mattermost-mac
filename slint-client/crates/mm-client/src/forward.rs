use serde::Deserialize;

use crate::{Client, Error, Post, Result};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ForwardTarget {
    pub id: String,
    pub name: String,
    pub handle: String,
}

#[derive(Deserialize)]
struct Channel {
    id: String,
    team_id: String,
    name: String,
    display_name: String,
    #[serde(rename = "type")]
    kind: String,
    delete_at: i64,
}

impl Channel {
    fn public_in(&self, team: &str) -> bool {
        !self.id.is_empty()
            && !team.is_empty()
            && self.team_id == team
            && self.kind == "O"
            && self.delete_at == 0
    }

    fn target(self) -> ForwardTarget {
        ForwardTarget {
            id: self.id,
            name: if self.display_name.is_empty() {
                self.name.clone()
            } else {
                self.display_name
            },
            handle: self.name,
        }
    }
}

/// The identity and revision of the visible post. Forwarding does not
/// deserialize or retain its body, attachments, metadata, or reactions.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize)]
pub struct ForwardPost {
    pub id: String,
    pub channel_id: String,
    root_id: String,
    user_id: String,
    create_at: i64,
    edit_at: i64,
    delete_at: i64,
}

impl From<&Post> for ForwardPost {
    fn from(post: &Post) -> Self {
        Self {
            id: post.id.clone(),
            channel_id: post.channel_id.clone(),
            root_id: post.root_id.clone(),
            user_id: post.user_id.clone(),
            create_at: post.created_at,
            edit_at: post.edited_at,
            delete_at: 0,
        }
    }
}

#[derive(Debug)]
pub enum ForwardError {
    Access(Error),
    RoomAccess { room: String, error: Error },
    Changed,
}

impl From<Error> for ForwardError {
    fn from(error: Error) -> Self {
        Self::Access(error)
    }
}

impl Client {
    async fn forward_channel(
        &self,
        team: &str,
        id: &str,
    ) -> std::result::Result<ForwardTarget, ForwardError> {
        let channel: Channel =
            self.fresh_get(&["channels", id])
                .await
                .map_err(|error| ForwardError::RoomAccess {
                    room: id.to_owned(),
                    error,
                })?;
        if channel.id != id || !channel.public_in(team) {
            return Err(ForwardError::Changed);
        }
        Ok(channel.target())
    }

    async fn forward_membership(&self, room: &str) -> std::result::Result<(), ForwardError> {
        self.require_membership(room)
            .await
            .map_err(|error| ForwardError::RoomAccess {
                room: room.to_owned(),
                error,
            })
    }

    async fn forward_team_membership(&self, team: &str) -> Result<()> {
        #[derive(Deserialize)]
        struct TeamMember {
            team_id: String,
            user_id: String,
            delete_at: i64,
        }
        let user = &self.me().id;
        let member: TeamMember = self.fresh_get(&["teams", team, "members", user]).await?;
        if member.team_id != team || member.user_id != *user || member.delete_at != 0 {
            return Err(Error::InvalidResponse);
        }
        Ok(())
    }

    pub async fn forward_targets(
        &self,
        team: &str,
        source: &str,
    ) -> std::result::Result<Vec<ForwardTarget>, ForwardError> {
        self.forward_channel(team, source).await?;
        self.forward_membership(source).await?;
        let channels: Vec<Channel> = self
            .fresh_get(&["users", &self.me().id, "teams", team, "channels"])
            .await?;
        Ok(channels
            .into_iter()
            .filter(|channel| {
                channel.id != source && channel.public_in(team) && !channel.name.is_empty()
            })
            .map(Channel::target)
            .collect())
    }

    pub async fn prepare_forward_link(
        &self,
        team: &str,
        source: &ForwardPost,
        target: &ForwardTarget,
    ) -> std::result::Result<String, ForwardError> {
        if source.channel_id == target.id
            || source.id.is_empty()
            || source.user_id.is_empty()
            || source.create_at <= 0
            || source.delete_at != 0
        {
            return Err(ForwardError::Changed);
        }
        let (fresh_target, _, _) = tokio::try_join!(
            self.forward_channel(team, &target.id),
            self.forward_channel(team, &source.channel_id),
            async {
                self.forward_team_membership(team)
                    .await
                    .map_err(ForwardError::from)
            },
        )?;
        if &fresh_target != target {
            return Err(ForwardError::Changed);
        }

        tokio::try_join!(
            self.forward_membership(&source.channel_id),
            self.forward_membership(&target.id),
        )?;
        let current: ForwardPost = self.fresh_get(&["posts", &source.id]).await?;
        if &current != source {
            return Err(ForwardError::Changed);
        }
        Ok(self.post_permalink(&source.id)?)
    }
}
