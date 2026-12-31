use crate::{Client, Error, RawChannel, RawPost, Result, Room, StatusCode};

pub struct DraftLocation {
    pub room: Room,
    pub thread_label: Option<String>,
}

impl Client {
    /// Resolve only the exact live channel and optional root for this account.
    /// Membership is checked after the metadata reads, including public rooms.
    pub async fn verify_draft_location(
        &self,
        room: &str,
        root: Option<&str>,
    ) -> Result<DraftLocation> {
        let (channel, post) = self
            .read_draft_target(room, root, Error::Http(StatusCode::NOT_FOUND))
            .await?;
        let thread_label = post.map(|post| {
            post.message
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .unwrap_or_default()
                .chars()
                .take(96)
                .collect()
        });
        let peer = channel.peer(&self.me().id);
        self.resolve_profiles(peer).await;
        self.require_membership(room).await?;
        let profiles = self.profiles.read().map_err(|_| Error::InvalidResponse)?;
        let name = peer.and_then(|id| profiles.names.get(id).map(String::as_str));
        Ok(DraftLocation {
            room: channel.into_room(name, None),
            thread_label,
        })
    }

    /// Check the exact destination and account membership for a local discard.
    pub async fn require_draft_location_access(
        &self,
        room: &str,
        root: Option<&str>,
    ) -> Result<()> {
        self.read_draft_target(room, root, Error::InvalidResponse)
            .await?;
        self.require_membership(room).await
    }

    async fn read_draft_target(
        &self,
        room: &str,
        root: Option<&str>,
        mismatched: Error,
    ) -> Result<(RawChannel, Option<RawPost>)> {
        let channel: RawChannel = self.fresh_get(&["channels", room]).await?;
        if channel.id != room {
            return Err(mismatched);
        }
        if channel.delete_at != 0 {
            return Err(Error::Http(StatusCode::NOT_FOUND));
        }
        let post = if let Some(root) = root {
            let post: RawPost = self.fresh_get(&["posts", root]).await?;
            if post.id != root || post.channel_id != room || !post.root_id.is_empty() {
                return Err(mismatched);
            }
            if post.delete_at != 0 {
                return Err(Error::Http(StatusCode::NOT_FOUND));
            }
            Some(post)
        } else {
            None
        };
        Ok((channel, post))
    }
}
