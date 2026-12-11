//! Quiet opt-in notification foundation. The OS receives a random identifier
//! and fixed copy only; it never receives a message, URL, or account identifier.
use std::{
    collections::VecDeque,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use crate::{ChannelMember, Client, OpenOriginal, RawChannel, Result, reactions::validate_post_id};

const RECENT: Duration = Duration::from_secs(60);
const ROUTE_LIFETIME: Duration = Duration::from_secs(15 * 60);
const MAX_ROUTES: usize = 128;
const MAX_SEEN: usize = 512;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirectPostEvent {
    post: String,
    room: String,
    sender: String,
    created_ms: u64,
}

impl DirectPostEvent {
    pub(crate) fn from_post(
        post: &Value,
        channel_kind: &str,
        channel: Option<&str>,
    ) -> Option<Self> {
        // Top-level non-system messages in signed-in DMs/GM only for this first slice.
        // Don't infer meaning by scanning message text or WebSocket mention arrays.
        if !matches!(channel_kind, "D" | "G")
            || post["root_id"].as_str() != Some("")
            || post["type"].as_str() != Some("")
        {
            return None;
        }
        let (id, room, sender) = (
            post["id"].as_str()?,
            post["channel_id"].as_str()?,
            post["user_id"].as_str()?,
        );
        if [id, room, sender]
            .iter()
            .any(|id| validate_post_id(id).is_err())
            || channel.is_some_and(|expected| expected != room)
        {
            return None;
        }
        Some(Self {
            post: id.into(),
            room: room.into(),
            sender: sender.into(),
            created_ms: post["create_at"].as_u64()?,
        })
    }

    /// Non-content channel identifier for the presentation layer to recheck focus.
    pub fn room(&self) -> &str {
        &self.room
    }

    fn fresh(&self, now_ms: u64) -> bool {
        self.created_ms > 0
            && self.created_ms <= now_ms.saturating_add(10_000)
            && now_ms.saturating_sub(self.created_ms) <= RECENT.as_millis() as u64
    }
}

struct Activation {
    opaque: Uuid,
    post: String,
    issued: Instant,
}

/// One instance per login epoch, keeping only identifiers in memory. On sign
/// out or account/server switch the owner must drop it and clear delivered OS
/// items. Connecting/reconnecting does not create a new instance.
pub struct NotificationInbox {
    account: String,
    workspace: url::Url,
    enabled: bool,
    seen: VecDeque<(String, Instant)>,
    activations: VecDeque<Activation>,
}

impl NotificationInbox {
    pub fn new(client: &Client) -> Self {
        Self {
            account: client.me().id.clone(),
            workspace: client.server.clone(),
            enabled: false,
            seen: VecDeque::new(),
            activations: VecDeque::new(),
        }
    }

    /// UI should pass true only after explicit local opt-in and OS permission.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.activations.clear();
        }
    }

    /// Static content for the OS, independent of sender, workspace, or message.
    pub fn copy() -> (&'static str, &'static str) {
        ("Postroom", "New message")
    }

    fn matches(&self, client: &Client) -> bool {
        self.account == client.me().id && self.workspace == client.server
    }

    /// Resolve the server's current authorizations and settings, returning only
    /// an opaque click ID. The caller must recheck that this is still the current
    /// enabled epoch and not the focused room before presenting asynchronously.
    pub async fn prepare(
        &mut self,
        client: &Client,
        event: &DirectPostEvent,
        focused_room: Option<&str>,
    ) -> Result<Option<Uuid>> {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_millis().try_into().unwrap_or(u64::MAX));
        if !self.matches(client) || event.sender == self.account || !event.fresh(now_ms) {
            return Ok(None);
        }
        let now = Instant::now();
        self.seen
            .retain(|(_, timestamp)| now.duration_since(*timestamp) <= RECENT);
        if self.seen.iter().any(|(id, _)| *id == event.post) {
            return Ok(None);
        }
        // Don't retry the same live event later after focus or mute changes.
        // After rate saturation fail closed until old entries expire rather
        // than evicting recent IDs and potentially alerting on replay.
        if self.seen.len() == MAX_SEEN {
            return Ok(None);
        }
        self.seen.push_back((event.post.clone(), now));
        if !self.enabled
            || focused_room == Some(event.room.as_str())
            || !client.direct_notifications_allowed(&event.room).await?
        {
            return Ok(None);
        }
        self.activations
            .retain(|activation| now.duration_since(activation.issued) <= ROUTE_LIFETIME);
        if self.activations.len() == MAX_ROUTES {
            self.activations.pop_front();
        }
        let opaque = Uuid::new_v4();
        self.activations.push_back(Activation {
            opaque,
            post: event.post.clone(),
            issued: now,
        });
        Ok(Some(opaque))
    }

    /// Consume a notification once and use the same authenticated route used
    /// by message links. No stored context, privileged shortcut or auto-join.
    pub async fn open(&mut self, client: &Client, opaque: Uuid) -> Result<Option<OpenOriginal>> {
        let Some(post) = self.take(client, opaque) else {
            return Ok(None);
        };
        client.open_original(&post).await.map(Some)
    }

    /// Consume an account-bound capability for the existing controller's
    /// normal authenticated navigation, which rechecks room permissions.
    pub fn take(&mut self, client: &Client, opaque: Uuid) -> Option<String> {
        if !self.enabled || !self.matches(client) {
            return None;
        }
        let at = self
            .activations
            .iter()
            .position(|entry| entry.opaque == opaque)?;
        let entry = self.activations.remove(at)?;
        (entry.issued.elapsed() <= ROUTE_LIFETIME).then_some(entry.post)
    }
}

#[derive(Deserialize)]
struct DesktopProfile {
    id: String,
    notify_props: std::collections::HashMap<String, String>,
}

#[derive(Deserialize)]
struct Status {
    user_id: String,
    status: String,
}

impl Client {
    async fn direct_notifications_allowed(&self, channel: &str) -> Result<bool> {
        let channel_path = ["channels", channel];
        let member_path = ["channels", channel, "members", &self.me().id];
        let status_path = ["users", &self.me().id, "status"];
        let (room, member, me, status): (RawChannel, ChannelMember, DesktopProfile, Status) = tokio::try_join!(
            self.get(&channel_path),
            self.get(&member_path),
            self.get(&["users", "me"]),
            self.get(&status_path),
        )?;
        Ok(room.id == channel
            && room.delete_at == 0
            && room.direct()
            && member.channel_id == channel
            && me.id == self.me().id
            && status.user_id == me.id
            && status.status != "dnd"
            && member
                .notify_props
                .get("mark_unread")
                .is_some_and(|value| value == "all")
            && matches!(
                me.notify_props.get("desktop").map(String::as_str),
                Some("all" | "mention")
            )
            && matches!(
                member.notify_props.get("desktop").map(String::as_str),
                Some("all" | "mention" | "default")
            ))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    const POST: &str = "abcdefghijklmnopqrstuvwxyz";
    const ROOM: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbb";
    const SENDER: &str = "cccccccccccccccccccccccccc";

    #[test]
    fn routing_candidate_is_fresh_body_free_and_narrow() {
        let mut post = json!({"id": POST, "channel_id": ROOM, "user_id": SENDER,
            "root_id": "", "type": "", "create_at": 61_000, "message": "private value"});
        let candidate = DirectPostEvent::from_post(&post, "D", Some(ROOM)).unwrap();
        assert!(candidate.fresh(121_000));
        assert!(!candidate.fresh(121_001));
        assert!(!candidate.fresh(50_999));
        assert!(!format!("{candidate:?}").contains("private value"));
        assert_eq!(NotificationInbox::copy(), ("Postroom", "New message"));
        assert!(DirectPostEvent::from_post(&post, "O", None).is_none());
        assert!(DirectPostEvent::from_post(&post, "D", Some(POST)).is_none());
        post["root_id"] = json!(POST);
        assert!(DirectPostEvent::from_post(&post, "D", None).is_none());
        post["root_id"] = json!("");
        post["type"] = json!("system_join_channel");
        assert!(DirectPostEvent::from_post(&post, "D", None).is_none());
    }
}
