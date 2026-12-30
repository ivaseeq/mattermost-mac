use reqwest::{Method, header};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::watch;

use super::{Client, Error, Result, body, checked};
mod custom_status;
pub(crate) use custom_status::is_self_custom_status_event;
pub use custom_status::{
    CUSTOM_STATUS_TEXT_LIMIT, CustomStatus, CustomStatusSnapshot, CustomStatusUpdate,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Presence {
    Online,
    Away,
    DoNotDisturb,
    Offline,
    OutOfOffice,
}

impl Presence {
    pub fn from_wire(value: &str) -> Option<Self> {
        Some(match value {
            "online" => Self::Online,
            "away" => Self::Away,
            "dnd" => Self::DoNotDisturb,
            "offline" => Self::Offline,
            "ooo" => Self::OutOfOffice,
            _ => return None,
        })
    }

    pub fn as_wire(self) -> &'static str {
        match self {
            Self::Online => "online",
            Self::Away => "away",
            Self::DoNotDisturb => "dnd",
            Self::Offline => "offline",
            Self::OutOfOffice => "ooo",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SelfPresence {
    pub status: Presence,
    manual: bool,
    dnd_end_time: i64,
}

impl SelfPresence {
    pub fn has_timed_dnd(self) -> bool {
        self.status == Presence::DoNotDisturb && self.dnd_end_time != 0
    }

    pub fn editable(self) -> bool {
        self.status != Presence::OutOfOffice && !self.has_timed_dnd()
    }

    pub fn confirms(self, requested: Presence) -> bool {
        self.editable()
            && self.status == requested
            && self.manual == (requested != Presence::Online)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PresenceUpdate {
    ChangedBeforeWrite(SelfPresence),
    /// Live state advanced during preflight. No write was sent. Read again.
    Invalidated,
    Readback(SelfPresence),
}

#[derive(Deserialize)]
struct WirePresence {
    user_id: String,
    status: String,
    manual: bool,
    #[serde(default)]
    dnd_end_time: i64,
}

impl WirePresence {
    fn verify(self, user_id: &str) -> Result<SelfPresence> {
        if user_id.is_empty() || self.user_id != user_id || self.dnd_end_time < 0 {
            return Err(Error::InvalidResponse);
        }
        Ok(SelfPresence {
            status: Presence::from_wire(&self.status).ok_or(Error::InvalidResponse)?,
            manual: self.manual,
            dnd_end_time: self.dnd_end_time,
        })
    }
}

impl Client {
    /// Invalidations from the existing authenticated WebSocket. The values
    /// carry no account, status or message contents.
    pub fn self_presence_changes(&self) -> watch::Receiver<u64> {
        self.presence_changes.subscribe()
    }

    pub(super) fn invalidate_self_presence(&self) {
        self.presence_changes
            .send_modify(|revision| *revision = revision.wrapping_add(1));
    }

    pub async fn self_presence(&self) -> Result<SelfPresence> {
        #[derive(Deserialize)]
        struct Identity {
            id: String,
        }
        let identity: Identity = body(checked(
            self.request(Method::GET, &["users", "me"])?
                .header(header::CACHE_CONTROL, "no-cache, no-store")
                .send()
                .await,
        )?)
        .await?;
        if identity.id != self.me().id || identity.id.is_empty() {
            return Err(Error::InvalidResponse);
        }
        self.read_presence().await
    }

    /// Set only this authenticated account's availability after a fresh
    /// identity and status check. A device or a server can still change it
    /// concurrently, so always read the result back independently.
    pub async fn update_self_presence(
        &self,
        expected: SelfPresence,
        requested: Presence,
        still_current: impl FnOnce() -> bool,
    ) -> Result<PresenceUpdate> {
        if requested == Presence::OutOfOffice {
            return Err(Error::InvalidInput(
                "Out of office is not an availability choice.",
            ));
        }
        let live = self.self_presence_changes();
        let before = self.self_presence().await?;
        // Leaving OOO can disable the auto-responder server-side. A zero
        // DND expiry would also overwrite a running timed DND.
        if live.has_changed().unwrap_or(true) {
            return Ok(PresenceUpdate::Invalidated);
        }
        if before != expected || !before.editable() {
            return Ok(PresenceUpdate::ChangedBeforeWrite(before));
        }
        if !still_current() {
            return Err(Error::InvalidInput("The current account changed."));
        }
        let id = self.me().id.as_str();
        let response: WirePresence = body(checked(
            self.request(Method::PUT, &["users", id, "status"])?
                .json(&serde_json::json!({"user_id": id, "status": requested.as_wire()}))
                .send()
                .await,
        )?)
        .await?;
        response.verify(id)?;
        Ok(PresenceUpdate::Readback(self.read_presence().await?))
    }

    async fn read_presence(&self) -> Result<SelfPresence> {
        let id = self.me().id.as_str();
        let response: WirePresence = body(checked(
            self.request(Method::GET, &["users", id, "status"])?
                .header(header::CACHE_CONTROL, "no-cache, no-store")
                .send()
                .await,
        )?)
        .await?;
        response.verify(id)
    }
}

pub(super) fn is_self_presence_event(envelope: &Value, viewer: &str) -> bool {
    !viewer.is_empty()
        && envelope["event"] == "status_change"
        && envelope["data"]["user_id"].as_str() == Some(viewer)
        && envelope["broadcast"]["user_id"]
            .as_str()
            .is_none_or(|recipient| recipient.is_empty() || recipient == viewer)
}

#[cfg(test)]
mod tests;
