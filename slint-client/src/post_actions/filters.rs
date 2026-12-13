use super::{Actions, PostActions, Rc};
use chrono::{Datelike, Days, Local, NaiveDate, TimeZone};
use mm_client::ActionPage;
use slint::{ComponentHandle, Model};

#[derive(Clone, Default)]
pub(super) struct SearchFilters {
    team: String,
    channel: Option<Channel>,
    author: String,
    day: Option<Day>,
}

#[derive(Clone)]
struct Channel {
    id: String,
    label: String,
}

pub(super) struct FilterDraft {
    team: String,
    channel: Option<Channel>,
}

#[derive(Clone)]
struct Day {
    date: NaiveDate,
    terms: String,
    start: i64,
    end: i64,
    offset: i32,
}

pub(super) struct SearchPlan {
    pub terms: String,
    pub team: Option<String>,
    pub offset: Option<i32>,
    filters: SearchFilters,
}

impl SearchFilters {
    pub(super) fn active(&self) -> bool {
        self.channel.is_some() || !self.author.is_empty() || self.day.is_some()
    }

    pub(super) fn prepare(&self, text: &str) -> Result<SearchPlan, &'static str> {
        if (!self.author.is_empty() && has_operator(text, &["from"], false))
            || (self.day.is_some() && has_operator(text, &["on", "before", "after"], true))
        {
            return Err("operator-conflict");
        }
        let mut terms = Vec::new();
        let author;
        if !self.author.is_empty() {
            author = format!("from:{}", self.author);
            terms.push(author.as_str());
        }
        if let Some(day) = &self.day {
            terms.push(&day.terms);
        }
        if !text.trim().is_empty() {
            // Prepend complete operators so a dangling operator or an open
            // quotation in the free text cannot consume a generated value.
            terms.push(text.trim());
        }
        if terms.is_empty() {
            return Err("empty");
        }
        Ok(SearchPlan {
            terms: terms.join(" "),
            team: self.active().then(|| self.team.clone()),
            offset: self.day.as_ref().map(|day| day.offset),
            filters: self.clone(),
        })
    }
}

impl SearchPlan {
    pub fn restrict(&self, page: &mut ActionPage) {
        page.posts.retain(|post| {
            self.filters
                .channel
                .as_ref()
                .is_none_or(|channel| post.channel_id == channel.id)
                && (self.filters.author.is_empty()
                    || post.author.eq_ignore_ascii_case(&self.filters.author))
                && self
                    .filters
                    .day
                    .as_ref()
                    .is_none_or(|day| (day.start..day.end).contains(&post.created_at))
        });
    }
}

fn has_operator(text: &str, names: &[&str], include_exclusions: bool) -> bool {
    let mut parts = text.split('"').enumerate().peekable();
    while let Some((index, part)) = parts.next() {
        // Mattermost splits on quotation boundaries and treats the tail of
        // an unclosed quotation as words too.
        if index % 2 == 1 && parts.peek().is_some() {
            continue;
        }
        if part.split_whitespace().any(|word| {
            let word = if include_exclusions {
                word.strip_prefix('-').unwrap_or(word)
            } else {
                word
            };
            word.split_once(':')
                .is_some_and(|(name, _)| names.iter().any(|key| name.eq_ignore_ascii_case(key)))
        }) {
            return true;
        }
    }
    false
}

fn username(text: &str) -> Result<String, &'static str> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(String::new());
    }
    let name = text.strip_prefix('@').unwrap_or(text);
    if !(1..=64).contains(&name.len())
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    {
        return Err("author");
    }
    Ok(name.to_ascii_lowercase())
}

fn date(text: &str) -> Result<NaiveDate, &'static str> {
    let text = text.trim();
    if text.len() != 10
        || !text.bytes().enumerate().all(|(index, byte)| {
            if index == 4 || index == 7 {
                byte == b'-'
            } else {
                byte.is_ascii_digit()
            }
        })
    {
        return Err("date");
    }
    NaiveDate::parse_from_str(text, "%Y-%m-%d")
        .ok()
        .filter(|date| date.year() > 0)
        .ok_or("date")
}

fn local_day(date: NaiveDate) -> Result<Day, &'static str> {
    let midnight = |date: NaiveDate| {
        Local
            .from_local_datetime(&date.and_hms_opt(0, 0, 0).unwrap())
            .single()
            .ok_or("midnight")
    };
    let start = midnight(date)?;
    let end = midnight(date.succ_opt().ok_or("date")?)?;
    day_window(
        date,
        start.timestamp_millis(),
        end.timestamp_millis(),
        start.offset().local_minus_utc(),
    )
}

fn day_window(date: NaiveDate, start: i64, end: i64, offset: i32) -> Result<Day, &'static str> {
    let terms = match end - start {
        1..=86_400_000 => format!("on:{date}"),
        86_400_001..=172_800_000 => {
            // after is exclusive by calendar date, as is before. With the
            // offset at the first midnight this covers up to two local days.
            let previous = date
                .pred_opt()
                .filter(|date| date.year() > 0)
                .ok_or("date")?;
            let after_window = date
                .checked_add_days(Days::new(2))
                .filter(|date| date.year() <= 9999)
                .ok_or("date")?;
            format!("after:{previous} before:{after_window}")
        }
        _ => return Err("midnight"),
    };
    Ok(Day {
        date,
        terms,
        start,
        end,
        offset,
    })
}

impl Actions {
    pub(super) fn open_filters(&self) {
        if self.session().is_none() {
            return;
        }
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let global = window.global::<PostActions>();
        let team = window.get_selected_team().to_string();
        if team.is_empty()
            || !global.get_visible()
            || global.get_link_mode()
            || global.get_file_mode()
            || global.get_saved_mode()
            || global.get_mentions_mode()
            || global.get_pinned_mode()
        {
            return;
        }
        let mut state = self.state.borrow_mut();
        let room = window.get_selected_room().to_string();
        let channel = state.filters.channel.clone().or_else(|| {
            (!room.is_empty()).then(|| Channel {
                id: room,
                label: window.get_channel_name().to_string(),
            })
        });
        global.set_filter_author(state.filters.author.as_str().into());
        global.set_filter_date(
            state
                .filters
                .day
                .as_ref()
                .map(|day| day.date.to_string())
                .unwrap_or_default()
                .into(),
        );
        global.set_filter_use_channel(state.filters.channel.is_some());
        global.set_filter_channel_label(
            channel
                .as_ref()
                .map(|channel| channel.label.as_str())
                .unwrap_or_default()
                .into(),
        );
        global.set_filter_channel_available(channel.is_some());
        state.filter_draft = Some(FilterDraft { team, channel });
        drop(state);
        global.set_filter_error("".into());
        global.set_filters_open(true);
    }

    pub(super) fn cancel_filters(&self) {
        self.state.borrow_mut().filter_draft = None;
        if let Some(window) = self.window.upgrade() {
            let global = window.global::<PostActions>();
            global.set_filters_open(false);
            global.set_filter_author("".into());
            global.set_filter_date("".into());
            global.set_filter_channel_label("".into());
            global.set_filter_use_channel(false);
            global.set_filter_channel_available(false);
            global.set_filter_error("".into());
        }
    }

    pub(super) fn clear_filters(&self) {
        self.cancel_filters();
        self.state.borrow_mut().filters = SearchFilters::default();
        if let Some(window) = self.window.upgrade() {
            window.global::<PostActions>().set_filters_active(false);
        }
    }

    pub(super) fn apply_filters(self: &Rc<Self>) {
        if self.session().is_none() {
            return;
        }
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let global = window.global::<PostActions>();
        let terms = global.get_query();
        let filters = (|| {
            let state = self.state.borrow();
            let draft = state.filter_draft.as_ref().ok_or("scope")?;
            if draft.team != window.get_selected_team().as_str()
                || !global.get_visible()
                || global.get_link_mode()
                || global.get_saved_mode()
                || global.get_mentions_mode()
                || global.get_pinned_mode()
            {
                return Err("scope");
            }
            let channel = if global.get_filter_use_channel() {
                let channel = draft.channel.as_ref().ok_or("channel")?;
                if channel.id != window.get_selected_room().as_str()
                    && !window
                        .get_rooms()
                        .iter()
                        .any(|row| row.id == channel.id.as_str())
                {
                    return Err("channel");
                }
                Some(channel.clone())
            } else {
                None
            };
            let author = username(global.get_filter_author().as_str())?;
            let date_text = global.get_filter_date();
            let day = if date_text.trim().is_empty() {
                None
            } else {
                Some(local_day(date(date_text.as_str())?)?)
            };
            let filters = SearchFilters {
                team: draft.team.clone(),
                channel,
                author,
                day,
            };
            if filters.active() || !terms.trim().is_empty() {
                filters.prepare(terms.as_str())?;
            }
            Ok(filters)
        })();
        match filters {
            Ok(filters) => {
                global.set_filters_active(filters.active());
                self.state.borrow_mut().filters = filters;
                self.cancel_filters();
                if terms.trim().is_empty() && !global.get_filters_active() {
                    self.clear_search();
                } else {
                    global.invoke_submit_search(terms);
                }
            }
            Err(error) => global.set_filter_error(error.into()),
        }
    }
}

#[cfg(test)]
mod tests;
