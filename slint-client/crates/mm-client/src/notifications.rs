//! Notification eligibility and one-shot activation for an authenticated feed.
use std::{
    collections::{HashMap, VecDeque},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use reqwest::Method;
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use crate::{
    ChannelMember, Client, OpenOriginal, RawChannel, Result, body, checked,
    reactions::validate_post_id,
};

const RECENT: Duration = Duration::from_secs(60);
pub const NOTIFICATION_LIFETIME: Duration = Duration::from_secs(15 * 60);
pub const MAX_NOTIFICATIONS: usize = 128;
const MAX_SEEN: usize = 512;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NotificationEvent {
    post: String,
    room: String,
    root: String,
    sender: String,
    kind: String,
    created_ms: u64,
    mentioned: bool,
    followed: bool,
}

impl NotificationEvent {
    pub(crate) fn from_post(
        post: &Value,
        data: &Value,
        channel: Option<&str>,
        viewer: &str,
    ) -> Option<Self> {
        let kind = data["channel_type"].as_str()?;
        let forced = match &post["props"]["force_notification"] {
            Value::Bool(value) => *value,
            Value::String(value) => !value.is_empty(),
            _ => false,
        };
        if !matches!(kind, "D" | "G" | "O" | "P")
            || post["type"].as_str() != Some("")
            || post["delete_at"].as_i64().is_some_and(|value| value != 0)
            || (post["props"]["silent_notification"] == true && !forced)
        {
            return None;
        }
        let (id, room, root, sender) = (
            post["id"].as_str()?,
            post["channel_id"].as_str()?,
            post["root_id"].as_str()?,
            post["user_id"].as_str()?,
        );
        if [id, room, sender]
            .iter()
            .any(|id| validate_post_id(id).is_err())
            || (!root.is_empty() && validate_post_id(root).is_err())
            || channel.is_some_and(|expected| expected != room)
        {
            return None;
        }
        let includes_viewer = |field: &str| {
            data[field]
                .as_str()
                .and_then(|ids| serde_json::from_str::<Vec<String>>(ids).ok())
                .is_some_and(|ids| ids.iter().any(|id| id == viewer))
        };
        Some(Self {
            post: id.into(),
            room: room.into(),
            root: root.into(),
            sender: sender.into(),
            kind: kind.into(),
            created_ms: post["create_at"].as_u64()?,
            // Mattermost marks every group DM participant as mentioned.
            // That signal cannot establish an explicit mention for a
            // group whose channel preference is mentions-only.
            mentioned: kind != "G" && includes_viewer("mentions"),
            followed: !root.is_empty() && includes_viewer("followers"),
        })
    }

    pub fn room(&self) -> &str {
        &self.room
    }

    pub fn root(&self) -> Option<&str> {
        (!self.root.is_empty()).then_some(self.root.as_str())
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

/// Only the native notification bridge receives the optional preview.
pub struct PreparedNotification {
    pub key: Uuid,
    pub sound: bool,
    pub preview: Option<String>,
}

/// One instance per login epoch. Route capabilities and replay IDs live only
/// in memory and never leave this account and server.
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

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.activations.clear();
        }
    }

    pub fn copy() -> (&'static str, &'static str) {
        ("Postroom", "New message")
    }

    fn matches(&self, client: &Client) -> bool {
        self.account == client.me().id && self.workspace == client.server
    }

    pub async fn prepare(
        &mut self,
        client: &Client,
        event: &NotificationEvent,
        focused_room: Option<&str>,
        preview: bool,
    ) -> Result<Option<PreparedNotification>> {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_millis().try_into().unwrap_or(u64::MAX));
        if !self.matches(client) || event.sender == self.account || !event.fresh(now_ms) {
            return Ok(None);
        }
        let now = Instant::now();
        self.seen
            .retain(|(_, timestamp)| now.duration_since(*timestamp) <= RECENT);
        if self.seen.len() >= MAX_SEEN || self.seen.iter().any(|(id, _)| *id == event.post) {
            return Ok(None);
        }
        // Don't retry live events after an opt-in, focus or policy change.
        self.seen.push_back((event.post.clone(), now));
        if !self.enabled || focused_room == Some(event.room.as_str()) {
            return Ok(None);
        }
        let Some(sound) = client.notification_sound(event).await? else {
            return Ok(None);
        };
        // Confirm the post still exists with the same server-authorized context.
        // Do not build notifications from WebSocket or cached message text.
        let post: AlertPost = client.get(&["posts", &event.post]).await?;
        if post.id != event.post
            || post.channel_id != event.room
            || post.user_id != event.sender
            || post.root_id != event.root
            || post.delete_at != 0
            || !post.kind.is_empty()
        {
            return Ok(None);
        }
        client.require_membership(&event.room).await?;
        self.activations
            .retain(|activation| now.duration_since(activation.issued) <= NOTIFICATION_LIFETIME);
        if self.activations.len() == MAX_NOTIFICATIONS {
            self.activations.pop_front();
        }
        let key = Uuid::new_v4();
        self.activations.push_back(Activation {
            opaque: key,
            post: event.post.clone(),
            issued: now,
        });
        let preview = preview
            .then(|| preview_text(&post.message))
            .filter(|body| !body.is_empty());
        Ok(Some(PreparedNotification {
            key,
            sound,
            preview,
        }))
    }

    pub async fn open(&mut self, client: &Client, opaque: Uuid) -> Result<Option<OpenOriginal>> {
        let Some(post) = self.take(client, opaque) else {
            return Ok(None);
        };
        client.open_original(&post).await.map(Some)
    }

    pub fn take(&mut self, client: &Client, opaque: Uuid) -> Option<String> {
        if !self.enabled || !self.matches(client) {
            return None;
        }
        let at = self
            .activations
            .iter()
            .position(|entry| entry.opaque == opaque)?;
        let entry = self.activations.remove(at)?;
        (entry.issued.elapsed() <= NOTIFICATION_LIFETIME).then_some(entry.post)
    }
}

fn preview_text(message: &str) -> String {
    // Single line, no controls or embedded bidi directives, bounded in
    // characters. Content is shown as plain text, without names or attachments.
    message
        .chars()
        .take(160)
        .map(|character| {
            if character.is_whitespace() {
                ' '
            } else if character.is_control()
                || matches!(character, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            {
                '\u{fffd}'
            } else {
                character
            }
        })
        .collect::<String>()
        .trim()
        .to_owned()
}

#[derive(Deserialize)]
struct AlertPost {
    id: String,
    channel_id: String,
    root_id: String,
    user_id: String,
    delete_at: i64,
    #[serde(rename = "type")]
    kind: String,
    message: String,
}

#[derive(Deserialize)]
struct DesktopProfile {
    id: String,
    notify_props: HashMap<String, String>,
}

#[derive(Deserialize)]
struct Status {
    user_id: String,
    status: String,
}

#[derive(Deserialize)]
struct TeamUnread {
    msg_count: u64,
    mention_count: u64,
    msg_count_root: u64,
    mention_count_root: u64,
    #[serde(default)]
    thread_count: u64,
    #[serde(default)]
    thread_mention_count: u64,
}

fn property<'a>(props: &'a HashMap<String, String>, key: &str) -> &'a str {
    props.get(key).map_or("", String::as_str)
}

fn eligible(
    event: &NotificationEvent,
    user: &HashMap<String, String>,
    member: &HashMap<String, String>,
    status: &str,
    collapsed_threads: bool,
) -> bool {
    if !matches!(status, "online" | "away" | "offline") || property(member, "mark_unread") != "all"
    {
        return false;
    }
    let channel = property(member, "desktop");
    let level = match channel {
        "" | "default" => match property(user, "desktop") {
            "" => "all",
            "mention" if event.kind == "G" => "all",
            value => value,
        },
        value => value,
    };
    match level {
        "none" => false,
        "mention" if event.kind == "G" => false,
        "mention" => event.mentioned || event.followed || event.kind == "D",
        "all" => !collapsed_threads || event.root.is_empty() || event.mentioned || event.followed,
        _ => false,
    }
}

impl Client {
    async fn notification_sound(&self, event: &NotificationEvent) -> Result<Option<bool>> {
        let room_path = ["channels", &event.room];
        let member_path = ["channels", &event.room, "members", &self.me().id];
        let status_path = ["users", &self.me().id, "status"];
        let (room, member, me, status): (RawChannel, ChannelMember, DesktopProfile, Status) = tokio::try_join!(
            self.get(&room_path),
            self.get(&member_path),
            self.get(&["users", "me"]),
            self.get(&status_path),
        )?;
        if room.id != event.room
            || room.delete_at != 0
            || room.kind != event.kind
            || member.channel_id != event.room
            || me.id != self.me().id
            || status.user_id != me.id
        {
            return Ok(None);
        }
        let collapsed = event.root().is_some() && self.notification_collapsed_threads().await?;
        let mut event = event.clone();
        if !collapsed {
            event.followed = false;
        } else if event.followed && !event.mentioned && !room.team_id.is_empty() {
            event.followed = self.is_following_thread(&room.team_id, &event.root).await?;
        }
        Ok(eligible(
            &event,
            &me.notify_props,
            &member.notify_props,
            &status.status,
            collapsed,
        )
        .then(|| match property(&member.notify_props, "desktop_sound") {
            "on" => true,
            "off" => false,
            _ => {
                property(&me.notify_props, "desktop_sound") == "true"
                    || property(&me.notify_props, "desktop_sound") == "on"
            }
        }))
    }

    async fn notification_collapsed_threads(&self) -> Result<bool> {
        #[derive(Deserialize)]
        struct ClientConfig {
            #[serde(rename = "CollapsedThreads")]
            collapsed: String,
        }
        #[derive(Deserialize)]
        struct Preference {
            name: String,
            value: String,
        }

        let config: ClientConfig = body(checked(
            self.request(Method::GET, &["config", "client"])?
                .query(&[("format", "old")])
                .send()
                .await,
        )?)
        .await?;
        match config.collapsed.as_str() {
            "disabled" => Ok(false),
            "always_on" => Ok(true),
            "default_on" | "default_off" => {
                let default = config.collapsed == "default_on";
                let preferences: Vec<Preference> = self
                    .get(&["users", "me", "preferences", "display_settings"])
                    .await?;
                Ok(preferences
                    .iter()
                    .find(|pref| pref.name == "collapsed_reply_threads")
                    .map_or(default, |pref| pref.value == "on"))
            }
            _ => Err(crate::Error::InvalidResponse),
        }
    }

    /// Read-only, server-aggregated counts for the current authenticated
    /// account, including the teamless direct-conversation bucket.
    pub async fn notification_badge(&self) -> Result<u64> {
        let collapsed = self.notification_collapsed_threads().await?;
        let rows: Vec<TeamUnread> = body(checked(
            self.request(Method::GET, &["users", &self.me().id, "teams", "unread"])?
                // The server's empty exclude_team matches the teamless DM/GM
                // bucket. Use a value outside Mattermost's team ID domain.
                .query(&[("exclude_team", "none")])
                .query(&[("include_collapsed_threads", collapsed)])
                .send()
                .await,
        )?)
        .await?;
        Ok(rows.iter().fold(0_u64, |badge, row| {
            let unread = if collapsed {
                row.msg_count_root
                    .max(row.mention_count_root)
                    .saturating_add(row.thread_count.max(row.thread_mention_count))
            } else {
                row.msg_count.max(row.mention_count)
            };
            badge.saturating_add(unread)
        }))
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
    fn routing_candidate_is_fresh_body_free_and_account_scoped() {
        let mut post = json!({"id": POST, "channel_id": ROOM, "user_id": SENDER,
            "root_id": "", "type": "", "create_at": 61_000, "message": "private value"});
        let data = json!({"channel_type": "O", "mentions": format!(r#"["{ROOM}"]"#)});
        let candidate = NotificationEvent::from_post(&post, &data, Some(ROOM), ROOM).unwrap();
        assert!(candidate.fresh(121_000) && candidate.mentioned);
        assert!(!candidate.fresh(121_001));
        assert!(!candidate.fresh(50_999));
        assert!(!format!("{candidate:?}").contains("private value"));
        assert!(
            !NotificationEvent::from_post(&post, &data, None, POST)
                .unwrap()
                .mentioned
        );
        assert!(NotificationEvent::from_post(&post, &data, Some(POST), ROOM).is_none());
        post["props"] = json!({"silent_notification": true});
        assert!(NotificationEvent::from_post(&post, &data, None, ROOM).is_none());
        post["type"] = json!("system_join_channel");
        assert!(NotificationEvent::from_post(&post, &data, None, ROOM).is_none());
    }

    #[test]
    fn effective_policy_uses_channel_override_mentions_and_followers() {
        let mut event = NotificationEvent {
            post: POST.into(),
            room: ROOM.into(),
            root: String::new(),
            sender: SENDER.into(),
            kind: "P".into(),
            created_ms: 61_000,
            mentioned: false,
            followed: false,
        };
        let user = HashMap::from([("desktop".into(), "mention".into())]);
        let mut member = HashMap::from([("mark_unread".into(), "all".into())]);
        assert!(!eligible(&event, &user, &member, "online", true));
        event.mentioned = true;
        assert!(eligible(&event, &user, &member, "online", true));
        assert!(!eligible(&event, &user, &member, "dnd", true));
        assert!(!eligible(&event, &user, &member, "ooo", true));
        event.mentioned = false;
        event.root = POST.into();
        event.followed = true;
        assert!(eligible(&event, &user, &member, "away", true));
        member.insert("desktop".into(), "none".into());
        assert!(!eligible(&event, &user, &member, "online", true));
        member.insert("desktop".into(), "all".into());
        event.followed = false;
        assert!(!eligible(&event, &user, &member, "online", true));
        assert!(eligible(&event, &user, &member, "online", false));
        member.insert("mark_unread".into(), "mention".into());
        assert!(!eligible(&event, &user, &member, "online", false));
    }

    #[test]
    fn preview_is_bounded_and_single_line() {
        assert_eq!(preview_text(" test\n\u{202e}case\t"), "test �case");
        assert_eq!(preview_text(&"ы".repeat(300)).chars().count(), 160);
    }
}
