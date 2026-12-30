use reqwest::{Method, header};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::watch;

use crate::{Client, Error, Result, body, checked};

pub const CUSTOM_STATUS_TEXT_LIMIT: usize = 100;
const NO_EXPIRY: &str = "0001-01-01T00:00:00Z";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CustomStatus {
    pub emoji: String,
    pub text: String,
    pub duration: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
}

impl CustomStatus {
    fn valid_update(&self) -> bool {
        let duration_valid = match (self.duration.as_str(), self.expires_at.as_deref()) {
            ("", None) => true,
            (
                "thirty_minutes" | "one_hour" | "four_hours" | "today" | "this_week"
                | "date_and_time",
                Some(expiry),
            ) => !expiry.is_empty() && expiry != NO_EXPIRY,
            _ => false,
        };
        duration_valid
            && (!self.emoji.is_empty() || !self.text.trim().is_empty())
            && self.text.chars().count() <= CUSTOM_STATUS_TEXT_LIMIT
            && !self.text.chars().any(char::is_control)
            && !self.emoji.chars().any(char::is_control)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CustomStatusSnapshot {
    pub enabled: bool,
    pub current: Option<CustomStatus>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CustomStatusUpdate {
    ChangedBeforeWrite(CustomStatusSnapshot),
    Readback(CustomStatusSnapshot),
}

#[derive(Deserialize)]
struct Profile {
    id: String,
    props: Option<Props>,
}

#[derive(Deserialize)]
struct Props {
    #[serde(rename = "customStatus")]
    custom_status: Option<String>,
}

impl Profile {
    fn verify(self, self_id: &str) -> Result<Option<CustomStatus>> {
        if self_id.is_empty() || self.id != self_id {
            return Err(Error::InvalidResponse);
        }
        let Some(raw) = self
            .props
            .and_then(|props| props.custom_status)
            .filter(|raw| !raw.is_empty())
        else {
            return Ok(None);
        };
        let mut value: CustomStatus =
            serde_json::from_str(&raw).map_err(|_| Error::InvalidResponse)?;
        if matches!(value.expires_at.as_deref(), Some("" | NO_EXPIRY)) {
            value.expires_at = None;
        }
        Ok(Some(value))
    }
}

impl Client {
    pub fn self_custom_status_changes(&self) -> watch::Receiver<u64> {
        self.custom_status_changes.subscribe()
    }

    pub(crate) fn invalidate_self_custom_status(&self) {
        self.custom_status_changes
            .send_modify(|revision| *revision = revision.wrapping_add(1));
    }

    pub async fn self_custom_status(&self) -> Result<CustomStatusSnapshot> {
        #[derive(Deserialize)]
        struct ClientConfig {
            #[serde(rename = "EnableCustomUserStatuses")]
            enabled: Option<String>,
        }
        let config: ClientConfig = body(checked(
            self.request(Method::GET, &["config", "client"])?
                .header(header::CACHE_CONTROL, "no-cache, no-store")
                .send()
                .await,
        )?)
        .await?;
        let profile: Profile = body(checked(
            self.request(Method::GET, &["users", "me"])?
                .header(header::CACHE_CONTROL, "no-cache, no-store")
                .send()
                .await,
        )?)
        .await?;
        Ok(CustomStatusSnapshot {
            enabled: config.enabled.as_deref() == Some("true"),
            current: profile.verify(&self.me().id)?,
        })
    }

    /// Update only the authenticated user's custom status. The form provides
    /// an RFC3339 expiry when timed. Neither profile fields nor availability
    /// are sent; an empty choice clears via the dedicated DELETE.
    pub async fn update_self_custom_status(
        &self,
        expected: &CustomStatusSnapshot,
        desired: Option<&CustomStatus>,
        still_current: impl FnOnce() -> bool,
    ) -> Result<CustomStatusUpdate> {
        if desired.is_some_and(|status| !status.valid_update()) {
            return Err(Error::InvalidInput("Invalid custom status."));
        }
        let before = self.self_custom_status().await?;
        if !before.enabled || &before != expected {
            return Ok(CustomStatusUpdate::ChangedBeforeWrite(before));
        }
        if !still_current() {
            return Err(Error::InvalidInput("The current account changed."));
        }
        let route = ["users", "me", "status", "custom"];
        let request = if let Some(status) = desired {
            self.request(Method::PUT, &route)?.json(status)
        } else {
            self.request(Method::DELETE, &route)?
        };
        checked(request.send().await)?;
        Ok(CustomStatusUpdate::Readback(
            self.self_custom_status().await?,
        ))
    }
}

pub(crate) fn is_self_custom_status_event(envelope: &Value, viewer: &str) -> bool {
    !viewer.is_empty()
        && envelope["event"] == "user_updated"
        && envelope["data"]["user"]["id"].as_str() == Some(viewer)
        && envelope["broadcast"]["user_id"]
            .as_str()
            .is_none_or(|recipient| recipient.is_empty() || recipient == viewer)
}

#[cfg(test)]
mod tests;
