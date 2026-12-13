use super::{ChannelMetadata, Client, Error, Method, Result, checked};
use serde::Serialize;

#[cfg(test)]
mod tests;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChannelText {
    pub header: String,
    pub purpose: String,
}

impl ChannelText {
    pub fn valid(&self) -> bool {
        self.header.chars().count() <= 1024 && self.purpose.chars().count() <= 250
    }
}

#[derive(Debug)]
pub enum ChannelEdit {
    Ready(CheckedChannelEdit),
    Saved(ChannelText),
    Conflict,
    MembershipMissing,
    Unavailable,
}

/// Preflight approval for one channel. Commit with the client that prepared it.
#[derive(Debug)]
pub struct CheckedChannelEdit {
    team: String,
    channel: String,
    delta: TextDelta,
}

#[derive(Debug, Serialize)]
struct TextDelta {
    #[serde(skip_serializing_if = "Option::is_none")]
    header: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    purpose: Option<String>,
}

impl TextDelta {
    fn between(original: &ChannelText, draft: ChannelText) -> Self {
        Self {
            header: (original.header != draft.header).then_some(draft.header),
            purpose: (original.purpose != draft.purpose).then_some(draft.purpose),
        }
    }

    fn matches(&self, text: &ChannelText) -> bool {
        self.header
            .as_ref()
            .is_none_or(|header| header == &text.header)
            && self
                .purpose
                .as_ref()
                .is_none_or(|purpose| purpose == &text.purpose)
    }
}

fn access_denied(error: Error) -> bool {
    matches!(error.status(), Some(403 | 404))
}

impl Client {
    /// Verify that the editor still refers to a joined, readable, unchanged channel.
    pub async fn check_channel_edit(
        &self,
        team: &str,
        channel: &str,
        original: &ChannelText,
        draft: ChannelText,
    ) -> Result<ChannelEdit> {
        if !draft.valid() || draft == *original {
            return Err(Error::InvalidInput(
                "Enter a changed header or description within the length limits.",
            ));
        }
        let current = match self.read_channel_text_for_edit(team, channel).await {
            Ok(Some(current)) => current,
            Ok(None) => return Ok(ChannelEdit::MembershipMissing),
            Err(error) if access_denied(error) || error == Error::InvalidResponse => {
                return Ok(ChannelEdit::Unavailable);
            }
            Err(error) => return Err(error),
        };
        let delta = TextDelta::between(original, draft);
        if delta.matches(&current) {
            // A previous request may have succeeded without a response.
            return Ok(ChannelEdit::Saved(current));
        }
        if current != *original {
            return Ok(ChannelEdit::Conflict);
        }
        Ok(ChannelEdit::Ready(CheckedChannelEdit {
            team: team.into(),
            channel: channel.into(),
            delta,
        }))
    }

    /// Use only after checking that the initiating UI scope is still current.
    /// The server authorizes the channel property permission on this operation.
    pub async fn confirm_channel_edit(&self, edit: CheckedChannelEdit) -> Result<ChannelEdit> {
        let channel = &edit.channel;
        // Stock Mattermost 12.0.1 exposes ChannelPatch via PUT, with no
        // conditional write. Changes can race between preflight and this request.
        let ack = checked(
            self.request(Method::PUT, &["channels", channel, "patch"])?
                .json(&edit.delta)
                .send()
                .await,
        );
        if let Err(error) = &ack
            && error.is_unauthorized()
        {
            return Err(*error);
        }
        // A PATCH denial alone says nothing about the right to read this room.
        // A lost or uncertain acknowledgement still gets a readback.
        let (write_error, uncertain) = match ack {
            Ok(response) if response.status() == reqwest::StatusCode::OK => (None, None),
            Ok(_) => (None, Some(Error::InvalidResponse)),
            Err(error) if error.may_have_sent() => (None, Some(error)),
            Err(error) => (Some(error), None),
        };
        if let Some(error) = write_error {
            return match self.channel_notify_membership(channel).await {
                Ok(None) => Ok(ChannelEdit::MembershipMissing),
                Ok(Some(_)) => Err(error),
                Err(error) if error.status() == Some(403) => Ok(ChannelEdit::Unavailable),
                Err(error) => Err(error),
            };
        }
        let current = match self.read_channel_text_for_edit(&edit.team, channel).await {
            Ok(Some(current)) => current,
            Ok(None) => return Ok(ChannelEdit::MembershipMissing),
            Err(error) if access_denied(error) || error == Error::InvalidResponse => {
                return Ok(ChannelEdit::Unavailable);
            }
            Err(error) => return Err(error),
        };
        if edit.delta.matches(&current) {
            Ok(ChannelEdit::Saved(current))
        } else if let Some(error) = uncertain {
            Err(error)
        } else {
            Ok(ChannelEdit::Conflict)
        }
    }

    async fn read_channel_text_for_edit(
        &self,
        team: &str,
        channel: &str,
    ) -> Result<Option<ChannelText>> {
        let text = async {
            let info: ChannelMetadata = self.fresh_get(&["channels", channel]).await?;
            info.visibility(team, channel)?;
            self.require_channel_content(channel).await?;
            Ok(ChannelText {
                header: info.header,
                purpose: info.channel.purpose,
            })
        }
        .await;
        if text
            .as_ref()
            .is_err_and(|error: &Error| error.is_unauthorized())
        {
            return text.map(Some);
        }
        // Check own membership last. Only this exact GET can prove a 404
        // means the signed-in account no longer has membership.
        if self.channel_notify_membership(channel).await?.is_none() {
            return Ok(None);
        }
        text.map(Some)
    }
}
