use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::{self, Instant};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream,
    tungstenite::{Message, client::IntoClientRequest, protocol::WebSocketConfig},
};

use crate::{
    Client, NotificationEvent, address,
    presence::{is_self_custom_status_event, is_self_presence_event},
};

/// Invalidate the corresponding view and refresh it through the authenticated REST API.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LiveEvent {
    Connected,
    Disconnected,
    RoomsChanged,
    MembershipAdded { room: String, team: String },
    ChannelReadStateChanged,
    FavoritesChanged(Option<String>),
    MembershipChanged(Option<String>),
    PostChanged(Option<String>),
    ChannelChanged(String),
    ThreadChanged(String),
    Notification(NotificationEvent),
}

type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

impl Client {
    /// Open a reconnecting event feed from a Tokio runtime. Dropping the receiver closes the feed.
    pub fn subscribe(&self) -> mpsc::Receiver<LiveEvent> {
        let (sender, receiver) = mpsc::channel(64);
        let client = self.clone();
        tokio::spawn(async move { client.run_feed(sender).await });
        receiver
    }

    async fn run_feed(&self, sender: mpsc::Sender<LiveEvent>) {
        let mut delay = Duration::from_secs(1);
        loop {
            let started = Instant::now();
            tokio::select! {
                _ = sender.closed() => return,
                _ = self.stream_once(&sender) => {},
            }
            if sender.send(LiveEvent::Disconnected).await.is_err() {
                return;
            }
            if started.elapsed() >= Duration::from_secs(30) {
                delay = Duration::from_secs(1);
            }
            tokio::select! {
                _ = sender.closed() => return,
                _ = time::sleep(delay) => delay = (delay * 2).min(Duration::from_secs(30)),
            }
        }
    }

    async fn stream_once(&self, sender: &mpsc::Sender<LiveEvent>) -> Option<()> {
        let (mut socket, early) = time::timeout(HANDSHAKE_TIMEOUT, self.connect_websocket())
            .await
            .ok()??;
        sender.send(LiveEvent::Connected).await.ok()?;
        self.invalidate_self_presence();
        self.invalidate_self_custom_status();
        for event in early {
            sender.send(event).await.ok()?;
        }

        let mut heartbeat = time::interval(Duration::from_secs(35));
        let mut last_frame = Instant::now();
        loop {
            tokio::select! {
                incoming = socket.next() => {
                    let incoming = incoming?.ok()?;
                    last_frame = Instant::now();
                    match incoming {
                        Message::Text(text) => {
                            if let Ok(envelope) = serde_json::from_str::<Value>(&text) {
                                if is_self_presence_event(&envelope, &self.me().id) {
                                    self.invalidate_self_presence();
                                }
                                if is_self_custom_status_event(&envelope, &self.me().id) {
                                    self.invalidate_self_custom_status();
                                }
                                for event in invalidations(&envelope, &self.me().id) {
                                    sender.send(event).await.ok()?;
                                }
                            }
                        }
                        Message::Close(_) => return None,
                        Message::Ping(_) => socket.flush().await.ok()?,
                        _ => {}
                    }
                }
                _ = heartbeat.tick() => {
                    if last_frame.elapsed() > Duration::from_secs(90) { return None; }
                    socket.send(Message::Ping(Vec::new().into())).await.ok()?;
                }
            }
        }
    }

    async fn connect_websocket(&self) -> Option<(Socket, Vec<LiveEvent>)> {
        let mut url = address::endpoint(&self.server, &["websocket"]).ok()?;
        let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
        url.set_scheme(scheme).ok()?;
        let mut request = url.as_str().into_client_request().ok()?;
        request
            .headers_mut()
            .insert(reqwest::header::AUTHORIZATION, self.authorization.clone());
        let config = WebSocketConfig::default()
            .max_message_size(Some(1024 * 1024))
            .max_frame_size(Some(1024 * 1024));
        let (mut socket, _) =
            tokio_tungstenite::connect_async_with_config(request, Some(config), true)
                .await
                .ok()?;
        socket
            .send(Message::Text(
                json!({
                    "seq": 1, "action": "authentication_challenge", "data": {"token": self.token()}
                })
                .to_string()
                .into(),
            ))
            .await
            .ok()?;

        let mut early = Vec::new();
        while let Some(frame) = socket.next().await {
            match frame.ok()? {
                Message::Text(text) => {
                    let Ok(envelope) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };
                    if envelope["seq_reply"] == 1 {
                        return (envelope["status"] == "OK").then_some((socket, early));
                    }
                    if envelope["event"] == "hello" {
                        return Some((socket, early));
                    }
                    early.extend(invalidations(&envelope, &self.me().id));
                    if early.len() > 64 {
                        return None;
                    }
                }
                Message::Ping(_) => socket.flush().await.ok()?,
                Message::Close(_) => return None,
                _ => {}
            }
        }
        None
    }
}

fn nonempty(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.is_empty())
}

fn invalidations(envelope: &Value, viewer: &str) -> Vec<LiveEvent> {
    let data = &envelope["data"];
    let broadcast = &envelope["broadcast"];
    let channel = nonempty(&broadcast["channel_id"]).or_else(|| nonempty(&data["channel_id"]));
    match nonempty(&envelope["event"]) {
        Some("posted" | "post_edited" | "post_deleted") => {
            let post = data["post"]
                .as_str()
                .and_then(|text| serde_json::from_str::<Value>(text).ok());
            let mut events = Vec::with_capacity(2);
            let room =
                channel.or_else(|| post.as_ref().and_then(|post| nonempty(&post["channel_id"])));
            if let Some(id) = room {
                events.push(LiveEvent::ChannelChanged(id.to_owned()));
            }
            if let Some(post) = &post {
                if let Some(root) = nonempty(&post["root_id"]).or_else(|| nonempty(&post["id"])) {
                    events.push(LiveEvent::ThreadChanged(root.to_owned()));
                }
            }
            if envelope["event"] == "posted"
                && nonempty(&broadcast["user_id"]).is_none_or(|recipient| recipient == viewer)
                && let Some(post) = post
                    .as_ref()
                    .and_then(|post| NotificationEvent::from_post(post, data, channel, viewer))
            {
                events.push(LiveEvent::Notification(post));
            }
            if events.is_empty() {
                events.push(LiveEvent::RoomsChanged);
            }
            if envelope["event"] != "posted" {
                events.push(LiveEvent::PostChanged(room.map(str::to_owned)));
            }
            events
        }
        Some("reaction_added" | "reaction_removed") => {
            let mut events = Vec::with_capacity(2);
            if let Some(id) = channel {
                events.push(LiveEvent::ChannelChanged(id.to_owned()));
            }
            if let Some(root) = nonempty(&data["root_id"]).or_else(|| nonempty(&data["thread_id"]))
            {
                events.push(LiveEvent::ThreadChanged(root.to_owned()));
            }
            if events.is_empty() {
                events.push(LiveEvent::RoomsChanged);
            }
            events
        }
        Some("thread_updated" | "thread_read_changed" | "thread_follow_changed") => {
            nonempty(&data["thread_id"])
                .or_else(|| nonempty(&data["root_id"]))
                .map(|id| vec![LiveEvent::ThreadChanged(id.to_owned())])
                .unwrap_or_default()
        }
        Some("user_removed" | "leave_team" | "channel_member_updated")
            if nonempty(&broadcast["user_id"])
                .or_else(|| nonempty(&data["user_id"]))
                .is_none_or(|user| user == viewer) =>
        {
            let revoked_room = if envelope["event"] == "user_removed" {
                channel.map(str::to_owned)
            } else {
                None
            };
            vec![LiveEvent::MembershipChanged(revoked_room)]
        }
        Some(
            "sidebar_category_updated"
            | "sidebar_category_deleted"
            | "sidebar_category_created"
            | "sidebar_category_order_updated",
        ) if nonempty(&broadcast["user_id"]) == Some(viewer) => {
            vec![LiveEvent::FavoritesChanged(
                nonempty(&broadcast["team_id"]).map(str::to_owned),
            )]
        }
        Some("channel_deleted") => vec![LiveEvent::MembershipChanged(channel.map(str::to_owned))],
        Some("user_added")
            if nonempty(&data["user_id"]) == Some(viewer)
                && nonempty(&broadcast["user_id"]).is_none_or(|user| user == viewer)
                && let (Some(room), Some(team)) = (channel, nonempty(&data["team_id"])) =>
        {
            vec![LiveEvent::MembershipAdded {
                room: room.to_owned(),
                team: team.to_owned(),
            }]
        }
        Some("channel_viewed" | "multiple_channels_viewed" | "post_unread")
            if nonempty(&broadcast["user_id"])
                .or_else(|| nonempty(&data["user_id"]))
                .is_none_or(|user| user == viewer) =>
        {
            vec![LiveEvent::ChannelReadStateChanged]
        }
        Some(
            "channel_created"
            | "channel_updated"
            | "user_added"
            | "user_removed"
            | "added_to_team"
            | "leave_team"
            | "channel_member_updated"
            | "direct_added"
            | "group_added",
        ) => vec![LiveEvent::RoomsChanged],
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posted_reply_invalidates_both_channel_and_thread() {
        let event = json!({
            "event":"posted",
            "broadcast":{"channel_id":""},
            "data":{"post":r#"{"id":"reply","root_id":"root","channel_id":"room"}"#}
        });
        assert_eq!(
            invalidations(&event, "viewer"),
            [
                LiveEvent::ChannelChanged("room".into()),
                LiveEvent::ThreadChanged("root".into()),
            ]
        );
        assert_eq!(
            invalidations(
                &json!({"event":"user_removed","broadcast":{"user_id":"viewer"},"data":{"channel_id":"room"}}),
                "viewer",
            ),
            [LiveEvent::MembershipChanged(Some("room".into()))]
        );
        assert_eq!(
            invalidations(
                &json!({"event":"user_removed","data":{"user_id":"peer"}}),
                "viewer"
            ),
            [LiveEvent::RoomsChanged]
        );
        assert!(invalidations(&json!({"event":"typing"}), "viewer").is_empty());
    }

    #[test]
    fn sidebar_category_reorder_refreshes_only_the_viewers_team() {
        let mut event = json!({
            "event": "sidebar_category_order_updated",
            "broadcast": {"user_id": "viewer", "team_id": "alpha"},
            "data": {"order": ["two", "one"]}
        });
        assert_eq!(
            invalidations(&event, "viewer"),
            [LiveEvent::FavoritesChanged(Some("alpha".into()))]
        );
        assert!(invalidations(&event, "other").is_empty());
        event["broadcast"]["user_id"] = json!("");
        assert!(invalidations(&event, "viewer").is_empty());
    }

    #[test]
    fn user_added_requires_the_exact_viewer_and_channel_team() {
        let mut event = json!({
            "event": "user_added",
            "data": {"user_id": "viewer", "team_id": "team"},
            "broadcast": {"user_id": "viewer", "channel_id": "room", "team_id": ""}
        });
        let added = LiveEvent::MembershipAdded {
            room: "room".into(),
            team: "team".into(),
        };
        assert_eq!(invalidations(&event, "viewer"), [added.clone()]);
        event["broadcast"]["user_id"] = json!("");
        assert_eq!(invalidations(&event, "viewer"), [added]);
        for field in ["user_id", "team_id"] {
            let mut ambiguous = event.clone();
            ambiguous["data"].as_object_mut().unwrap().remove(field);
            assert_eq!(
                invalidations(&ambiguous, "viewer"),
                [LiveEvent::RoomsChanged]
            );
        }
        let mut misaddressed = event.clone();
        misaddressed["broadcast"]["user_id"] = json!("peer");
        assert_eq!(
            invalidations(&misaddressed, "viewer"),
            [LiveEvent::RoomsChanged]
        );
        assert_eq!(invalidations(&event, "peer"), [LiveEvent::RoomsChanged]);
        event["broadcast"]["channel_id"] = json!("");
        assert_eq!(invalidations(&event, "viewer"), [LiveEvent::RoomsChanged]);
    }

    #[test]
    fn read_state_events_are_distinct_and_scoped_to_the_viewer() {
        for kind in ["channel_viewed", "multiple_channels_viewed", "post_unread"] {
            assert_eq!(
                invalidations(
                    &json!({"event": kind, "broadcast":{"user_id":"viewer"}}),
                    "viewer"
                ),
                [LiveEvent::ChannelReadStateChanged]
            );
            assert_eq!(
                invalidations(&json!({"event": kind}), "viewer"),
                [LiveEvent::ChannelReadStateChanged]
            );
            assert!(
                invalidations(
                    &json!({"event": kind, "broadcast":{"user_id":"other"}}),
                    "viewer"
                )
                .is_empty()
            );
            assert!(
                invalidations(
                    &json!({"event": kind, "data":{"user_id":"other"}}),
                    "viewer"
                )
                .is_empty()
            );
        }
    }
}
