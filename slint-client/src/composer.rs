mod edit;
pub(crate) mod emoji_history;
mod enter;

#[cfg(test)]
pub(crate) use enter::wire_return_test_store;

use crate::{ComposerChoice, ComposerResults, ComposerTools, Postroom, Ui, controller::ClientSlot};
use i_slint_core::input::{InternalKeyEvent, KeyEvent, KeyEventType};
use mm_client::Client;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel, platform::WindowEvent};
use std::{
    cell::RefCell,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicI32, Ordering},
    },
    time::Duration,
};
use tokio::{
    runtime::Handle,
    task::JoinHandle,
    time::{sleep, timeout},
};

const LIMIT: usize = 6;

#[derive(Default)]
struct Lookup {
    serial: Arc<AtomicI32>,
    task: Option<JoinHandle<()>>,
}

impl Lookup {
    fn invalidate(&mut self) -> i32 {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.serial.fetch_add(1, Ordering::Relaxed) + 1
    }
}

pub(crate) fn wire(ui: &Postroom, runtime: Handle, clients: ClientSlot, state: Ui) {
    enter::wire(ui, runtime.clone(), clients.clone(), state.clone());
    let tools = ui.global::<ComposerTools>();
    tools.on_token(|text, cursor, anchor| {
        edit::token(text.as_str(), cursor, anchor).unwrap_or_default()
    });
    tools.on_format(|text, cursor, anchor, action| {
        edit::format(text.as_str(), cursor, anchor, action.as_str()).unwrap_or_default()
    });
    tools.on_completion(|text, token, value, picker| {
        edit::completion(text.as_str(), token, value.as_str(), picker).unwrap_or_default()
    });
    tools.on_replace_selection({
        let weak = ui.as_weak();
        move |replacement| {
            if let Some(ui) = weak.upgrade() {
                insert(&ui, replacement, KeyEventType::CommitComposition);
            }
        }
    });

    let pending = Rc::new(RefCell::new([Lookup::default(), Lookup::default()]));
    tools.on_cancel({
        let pending = pending.clone();
        move |reply| {
            pending.borrow_mut()[usize::from(reply)].invalidate();
        }
    });
    tools.on_search({
        let weak = ui.as_weak();
        move |marker, query, reply, picker| {
            let mut pending = pending.borrow_mut();
            let lookup = &mut pending[usize::from(reply)];
            let request = lookup.invalidate();
            let (epoch, membership, selection, recent) = {
                let state = state.lock().unwrap();
                (
                    state.view.epoch,
                    state.view.membership_revision,
                    state.view.selection.clone(),
                    if picker {
                        state.view.recent_emoji.clone()
                    } else {
                        Vec::new()
                    },
                )
            };
            let Some(destination) = selection.destination(reply) else {
                return 0;
            };
            let client = clients
                .lock()
                .unwrap()
                .as_ref()
                .filter(|(_, client_epoch)| *client_epoch == epoch)
                .map(|(client, _)| client.clone());
            let (weak, state) = (weak.clone(), state.clone());
            let ticket = CompletionTicket {
                epoch,
                membership,
                team: selection.team,
                destination,
                request,
                serial: lookup.serial.clone(),
            };
            lookup.task = Some(runtime.spawn(async move {
                if !query.is_empty() || marker != ":" {
                    sleep(Duration::from_millis(140)).await;
                }
                let (choices, recent_count) = if picker {
                    emoji_history::picker(&recent)
                } else {
                    (
                        search(
                            client.as_ref(),
                            marker.as_str(),
                            query.as_str(),
                            &ticket.team,
                            &ticket.destination.room,
                        )
                        .await,
                        0,
                    )
                };
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    ticket.publish(&ui, &state, choices, recent_count);
                });
            }));
            request
        }
    });
}

struct CompletionTicket {
    epoch: u64,
    membership: u64,
    team: String,
    destination: crate::Destination,
    request: i32,
    serial: Arc<AtomicI32>,
}

impl CompletionTicket {
    fn publish(self, ui: &Postroom, state: &Ui, choices: Vec<ComposerChoice>, recent_count: i32) {
        let reply = self.destination.root.is_some();
        let current = state.lock().unwrap();
        if self.request != self.serial.load(Ordering::Relaxed)
            || current.view.epoch != self.epoch
            || current.view.membership_revision != self.membership
            || current.view.selection.team != self.team
            || current.view.selection.destination(reply).as_ref() != Some(&self.destination)
        {
            return;
        }
        drop(current);
        show_results(ui, reply, self.request, choices, recent_count);
    }
}

// Both editors may contain results for rooms other than their destination.
// Invalidate queued callbacks synchronously, even on a stale navigation frame.
pub(crate) fn invalidate_access(ui: &Postroom) {
    let tools = ui.global::<ComposerTools>();
    for reply in [false, true] {
        tools.invoke_cancel(reply);
    }
    tools.set_channel(ComposerResults::default());
    tools.set_reply(ComposerResults::default());
    tools.set_access_revision(tools.get_access_revision().wrapping_add(1));
}

fn show_results(
    ui: &Postroom,
    reply: bool,
    request: i32,
    choices: Vec<ComposerChoice>,
    recent_count: i32,
) {
    let results = ComposerResults {
        request,
        choices: ModelRc::new(VecModel::from(choices)),
        recent_count,
    };
    let tools = ui.global::<ComposerTools>();
    if reply {
        tools.set_reply(results);
    } else {
        tools.set_channel(results);
    }
}

// Slint 1.19's public text setter resets the editor's undo history. Inserting
// through its pinned text-input event path records the edit, fires edited, and
// avoids touching the system clipboard or synthesizing a modified keystroke.
fn insert(ui: &Postroom, text: SharedString, event_type: KeyEventType) {
    let mut key_event = KeyEvent::default();
    key_event.text = text;
    let event = InternalKeyEvent {
        event_type,
        key_event,
        ..Default::default()
    };
    ui.window().dispatch_event(WindowEvent::internal(event));
}

async fn search(
    client: Option<&Client>,
    marker: &str,
    query: &str,
    team: &str,
    channel: &str,
) -> Vec<ComposerChoice> {
    if marker == ":" {
        let mut standard = standard_emoji(query);
        let custom = match client.filter(|_| !query.is_empty()) {
            Some(client) => timeout(
                Duration::from_millis(450),
                client.complete_custom_emoji(query),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default(),
            None => Vec::new(),
        };
        let custom_count = custom
            .len()
            .min(if standard.is_empty() { LIMIT } else { 2 });
        standard.truncate(LIMIT - custom_count);
        for name in custom.into_iter().take(custom_count) {
            let code = format!(":{name}:");
            let choice = ComposerChoice {
                label: code.as_str().into(),
                detail: "Custom emoji".into(),
                value: code.into(),
            };
            if name.eq_ignore_ascii_case(query) {
                standard.insert(0, choice);
            } else {
                standard.push(choice);
            }
        }
        return standard;
    }
    let Some(client) = client else {
        return Vec::new();
    };
    let names = match marker {
        "@" => client.complete_users(team, channel, query).await,
        "~" => client.complete_channels(team, query).await,
        _ => return Vec::new(),
    };
    names
        .unwrap_or_default()
        .into_iter()
        .map(|entry| {
            let value = format!("{marker}{}", entry.name);
            ComposerChoice {
                label: value.as_str().into(),
                detail: entry.detail.into(),
                value: value.into(),
            }
        })
        .collect()
}

fn standard_emoji(query: &str) -> Vec<ComposerChoice> {
    let query = query.to_ascii_lowercase();
    if query.is_empty() {
        return ["+1", "smile", "tada", "heart", "eyes", "rocket"]
            .into_iter()
            .filter_map(emojis::get_by_shortcode)
            .map(|emoji| emoji_choice(emoji, emoji.shortcode()))
            .collect();
    }
    let mut ranked: [Vec<_>; 4] = Default::default();
    for emoji in emojis::iter() {
        let exact = emoji.shortcodes().find(|alias| *alias == query);
        let prefix = emoji.shortcodes().find(|alias| alias.starts_with(&query));
        let (rank, alias) = if exact.is_some() {
            (0, exact)
        } else if prefix.is_some() {
            (1, prefix)
        } else if emoji
            .name()
            .split_ascii_whitespace()
            .any(|word| word.starts_with(&query))
        {
            (2, emoji.shortcode())
        } else if emoji.name().contains(&query) {
            (3, emoji.shortcode())
        } else {
            continue;
        };
        if ranked[rank].len() < LIMIT {
            ranked[rank].push(emoji_choice(emoji, alias));
        }
    }
    ranked.into_iter().flatten().take(LIMIT).collect()
}

fn emoji_choice(emoji: &emojis::Emoji, alias: Option<&str>) -> ComposerChoice {
    ComposerChoice {
        label: match alias {
            Some(alias) => format!("{} :{alias}:", emoji.as_str()).into(),
            None => emoji.as_str().into(),
        },
        detail: emoji.name().into(),
        value: emoji.as_str().into(),
    }
}

#[cfg(test)]
mod tests;
