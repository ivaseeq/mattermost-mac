use super::{Availability, Client, Dialog, Error, Rc};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use mm_client::{CUSTOM_STATUS_TEXT_LIMIT, CustomStatus, CustomStatusSnapshot, CustomStatusUpdate};
use slint::ComponentHandle;

#[derive(Default)]
pub(super) struct Editor {
    baseline: Option<CustomStatusSnapshot>,
    blocked: bool,
}

#[derive(Clone)]
pub(super) enum Request {
    Read(Read),
    Write {
        expected: CustomStatusSnapshot,
        desired: Option<CustomStatus>,
    },
}

#[derive(Clone)]
pub(super) enum Read {
    Reload,
    Live,
    Verify(Option<CustomStatus>),
    Conflict,
}

pub(super) enum Reply {
    Read(CustomStatusSnapshot),
    Write(CustomStatusUpdate),
}

impl Request {
    pub(super) async fn execute(
        self,
        client: &Client,
        still_current: impl FnOnce() -> bool,
    ) -> Result<Reply, Error> {
        match self {
            Self::Read(_) => client.self_custom_status().await.map(Reply::Read),
            Self::Write { expected, desired } => client
                .update_self_custom_status(&expected, desired.as_ref(), still_current)
                .await
                .map(Reply::Write),
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
struct Draft {
    emoji: String,
    text: String,
    duration: String,
}

impl Draft {
    fn from_status(status: Option<&CustomStatus>) -> Self {
        Self {
            emoji: status
                .map(|status| status.emoji.clone())
                .unwrap_or_default(),
            text: status.map(|status| status.text.clone()).unwrap_or_default(),
            duration: if status.is_some_and(|status| status.expires_at.is_some()) {
                "keep".into()
            } else {
                "".into()
            },
        }
    }

    fn get(global: &Availability<'_>) -> Self {
        Self {
            emoji: global.get_custom_emoji().into(),
            text: global.get_custom_text().into(),
            duration: global.get_custom_duration().into(),
        }
    }

    fn show(self, global: &Availability<'_>) {
        global.set_custom_emoji(self.emoji.into());
        global.set_custom_text(self.text.into());
        global.set_custom_duration(self.duration.into());
    }

    fn prepare(
        self,
        current: Option<&CustomStatus>,
        now: DateTime<Utc>,
    ) -> Result<CustomStatus, &'static str> {
        if self.text.chars().count() > CUSTOM_STATUS_TEXT_LIMIT
            || self.text.chars().any(char::is_control)
        {
            return Err("text");
        }
        if self.emoji.is_empty() && self.text.trim().is_empty() {
            return Err("empty");
        }
        if !matches!(
            self.emoji.as_str(),
            "" | "speech_balloon" | "calendar" | "hamburger"
        ) && !current.is_some_and(|status| self.emoji == status.emoji)
        {
            return Err("emoji");
        }
        let offset = match self.duration.as_str() {
            "" | "keep" => None,
            "thirty_minutes" => Some(Duration::minutes(30)),
            "one_hour" => Some(Duration::hours(1)),
            "four_hours" => Some(Duration::hours(4)),
            _ => return Err("expiry"),
        };
        let (duration, expires_at) = if self.duration == "keep" {
            let status = current.ok_or("expiry")?;
            if !expiry(status).is_some_and(|expiry| expiry > now) {
                return Err("expiry");
            }
            // Preserve the existing absolute timestamp, including a custom
            // duration chosen in another client. Do not renew it on text edits.
            let duration = if status.duration.is_empty() {
                "date_and_time".into()
            } else {
                status.duration.clone()
            };
            (duration, status.expires_at.clone())
        } else {
            (
                self.duration,
                offset.map(|offset| (now + offset).to_rfc3339_opts(SecondsFormat::Secs, true)),
            )
        };
        Ok(CustomStatus {
            emoji: self.emoji,
            text: self.text,
            duration,
            expires_at,
        })
    }
}

fn expiry(status: &CustomStatus) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(status.expires_at.as_deref()?)
        .ok()
        .map(|time| time.to_utc())
}

fn emoji_label(emoji: &str) -> String {
    match emoji {
        "" => String::new(),
        "speech_balloon" => "💬".into(),
        "calendar" => "📆".into(),
        "hamburger" => "🍔".into(),
        name => format!(
            ":{}:",
            name.chars()
                .filter(|char| !char.is_control())
                .take(48)
                .collect::<String>()
        ),
    }
}

fn show_status(global: &Availability<'_>, status: Option<&CustomStatus>) {
    let expired = status
        .and_then(expiry)
        .is_some_and(|expiry| expiry <= Utc::now());
    global.set_custom_has_status(status.is_some());
    global.set_custom_expired(expired);
    global.set_custom_current_text(
        status
            .map(|status| status.text.as_str())
            .unwrap_or_default()
            .into(),
    );
    global.set_custom_current_emoji(
        status
            .map(|status| emoji_label(&status.emoji))
            .unwrap_or_default()
            .into(),
    );
    global.set_custom_expiry(
        status
            .and_then(expiry)
            .map(|expiry| expiry.format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_default()
            .into(),
    );
    global.set_custom_has_expiry(status.is_some_and(|status| status.expires_at.is_some()));
}

pub(super) fn reset(global: &Availability<'_>) {
    global.set_custom_mode(false);
    global.set_custom_return_focus(false);
    global.set_custom_loaded(false);
    global.set_custom_editable(false);
    global.set_custom_available(false);
    global.set_custom_feedback("".into());
    show_status(global, None);
    Draft::from_status(None).show(global);
}

pub(super) fn wire(global: &Availability<'_>, panel: &Rc<Dialog>) {
    let handler = panel.clone();
    global.on_open_custom(move || handler.switch_custom(true));
    let handler = panel.clone();
    global.on_back_from_custom(move || handler.switch_custom(false));
    let handler = panel.clone();
    global.on_reload_custom(move || {
        handler.launch(super::Request::Custom(Request::Read(Read::Reload)))
    });
    let handler = panel.clone();
    global.on_save_custom(move || handler.submit_custom(false));
    let handler = panel.clone();
    global.on_clear_custom(move || handler.submit_custom(true));
}

impl Dialog {
    fn switch_custom(self: &Rc<Self>, custom: bool) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let global = window.global::<Availability>();
        if !global.get_visible() || global.get_custom_mode() == custom {
            return;
        }
        {
            let mut state = self.state.borrow_mut();
            if let Some(job) = state.job.take() {
                job.abort();
            }
            state.request = state.request.wrapping_add(1);
            state.custom = Editor::default();
        }
        reset(&global);
        global.set_custom_mode(custom);
        global.set_custom_return_focus(!custom);
        self.launch(if custom {
            super::Request::Custom(Request::Read(Read::Reload))
        } else {
            super::Request::Read
        });
    }

    fn submit_custom(self: &Rc<Self>, clear: bool) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let global = window.global::<Availability>();
        let expected = {
            let state = self.state.borrow();
            if !global.get_custom_mode() || state.job.is_some() || state.custom.blocked {
                return;
            }
            let Some(snapshot) = state
                .custom
                .baseline
                .clone()
                .filter(|snapshot| snapshot.enabled)
            else {
                return;
            };
            snapshot
        };
        let desired = if clear {
            if expected.current.is_none() {
                return;
            }
            None
        } else {
            match Draft::get(&global).prepare(expected.current.as_ref(), Utc::now()) {
                Ok(status) => Some(status),
                Err(error) => {
                    global.set_custom_feedback(error.into());
                    return;
                }
            }
        };
        global.set_custom_feedback("".into());
        self.launch(super::Request::Custom(Request::Write { expected, desired }));
    }

    pub(super) fn finish_custom(
        self: &Rc<Self>,
        global: &Availability<'_>,
        request: Request,
        reply: Result<Reply, Error>,
        newer_live: bool,
    ) {
        let (purpose, snapshot) = match (request, reply) {
            (Request::Read(purpose), Ok(Reply::Read(snapshot))) => (purpose, snapshot),
            (
                Request::Write { desired, .. },
                Ok(Reply::Write(CustomStatusUpdate::Readback(snapshot))),
            ) => (Read::Verify(desired), snapshot),
            (
                Request::Write { .. },
                Ok(Reply::Write(CustomStatusUpdate::ChangedBeforeWrite(snapshot))),
            ) => (Read::Conflict, snapshot),
            (request, Err(error)) => {
                let denied = matches!(error.status(), Some(401 | 403 | 501));
                let mut state = self.state.borrow_mut();
                state.custom.blocked = true;
                if denied {
                    state.custom.baseline = None;
                    show_status(global, None);
                    Draft::from_status(None).show(global);
                    global.set_custom_available(false);
                    global.set_custom_loaded(false);
                }
                global.set_custom_editable(false);
                global.set_custom_feedback(
                    if denied {
                        "denied"
                    } else if matches!(request, Request::Read(Read::Reload | Read::Live)) {
                        "load-failed"
                    } else {
                        "unconfirmed"
                    }
                    .into(),
                );
                drop(state);
                if newer_live && !denied {
                    self.launch(super::Request::Custom(Request::Read(Read::Live)));
                } else {
                    global.set_busy(false);
                }
                return;
            }
            _ => unreachable!("custom status request and reply must agree"),
        };
        if newer_live {
            self.launch(super::Request::Custom(Request::Read(purpose)));
            return;
        }
        let mut state = self.state.borrow_mut();
        let changed = state
            .custom
            .baseline
            .as_ref()
            .is_some_and(|old| old != &snapshot);
        let dirty = state
            .custom
            .baseline
            .as_ref()
            .is_some_and(|old| Draft::from_status(old.current.as_ref()) != Draft::get(global));
        let prior_feedback = global.get_custom_feedback();
        let (adopt, feedback) = match purpose {
            Read::Reload => (true, ""),
            Read::Live if state.custom.blocked => (false, prior_feedback.as_str()),
            Read::Live if changed && dirty => (false, "changed"),
            Read::Live => (changed || state.custom.baseline.is_none(), ""),
            Read::Verify(expected) if snapshot.enabled && snapshot.current == expected => (
                true,
                if expected.is_some() {
                    "saved"
                } else {
                    "cleared"
                },
            ),
            Read::Verify(_) => (false, "unconfirmed"),
            Read::Conflict => (false, "changed"),
        };
        show_status(global, snapshot.current.as_ref());
        global.set_custom_loaded(true);
        global.set_custom_available(snapshot.enabled);
        if adopt {
            Draft::from_status(snapshot.current.as_ref()).show(global);
            state.custom.baseline = Some(snapshot);
            state.custom.blocked = false;
        } else if !feedback.is_empty() {
            state.custom.blocked = true;
        }
        global.set_custom_editable(
            state
                .custom
                .baseline
                .as_ref()
                .is_some_and(|snapshot| snapshot.enabled)
                && !state.custom.blocked,
        );
        global.set_custom_feedback(feedback.into());
        global.set_busy(false);
    }
}

#[cfg(test)]
mod tests;
