use super::{Controller, Job, Snapshot, navigation_is_current};
use crate::workspace::{Destination, Selection};
use mm_client::{ChannelPostingAccess, PostingAccess, PostingRestriction};
use std::time::Duration;
use tokio::{sync::watch, task::AbortHandle, time::Instant};

const DWELL: Duration = Duration::from_millis(350);
const SAMPLE_FRESHNESS: Duration = Duration::from_millis(500);

#[derive(Clone)]
pub(crate) struct Visibility(watch::Sender<Option<VisibleEditors>>);

impl Default for Visibility {
    fn default() -> Self {
        Self(watch::channel(None).0)
    }
}

impl Visibility {
    pub(crate) fn clear(&self) {
        self.0.send_if_modified(|sample| sample.take().is_some());
    }

    pub(crate) fn sample(&self, address: Address, channel: bool, reply: bool, now: Instant) {
        if !channel && !reply {
            self.clear();
            return;
        }
        self.0.send_if_modified(|sample| {
            if let Some(previous) = sample
                && previous.address == address
                && previous.channel == channel
                && previous.reply == reply
                && now.saturating_duration_since(previous.sampled) <= SAMPLE_FRESHNESS
            {
                // Updating freshness need not wake a pending request.
                previous.sampled = now;
                false
            } else {
                *sample = Some(VisibleEditors {
                    address,
                    channel,
                    reply,
                    since: now,
                    sampled: now,
                });
                true
            }
        });
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Address {
    pub epoch: u64,
    pub intent: u64,
    pub membership: u64,
    pub selection: Selection,
}

impl Address {
    pub(crate) fn from_view(view: &Snapshot) -> Self {
        Self {
            epoch: view.epoch,
            intent: view.intent,
            membership: view.membership_revision,
            selection: view.selection.clone(),
        }
    }
}

pub(crate) struct VisibleEditors {
    address: Address,
    channel: bool,
    reply: bool,
    since: Instant,
    sampled: Instant,
}

impl VisibleEditors {
    fn stable(&self, address: &Address, now: Instant) -> bool {
        &self.address == address
            && now.saturating_duration_since(self.sampled) <= SAMPLE_FRESHNESS
            && now.saturating_duration_since(self.since) >= DWELL
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Restrictions {
    pub channel: Option<PostingRestriction>,
    pub reply: Option<PostingRestriction>,
}

#[derive(Clone, Debug)]
pub(super) struct Check {
    address: Address,
    generation: u64,
    reply: bool,
    membership_add: Option<super::channel_directory::MembershipAddStamp>,
}

#[derive(Default)]
pub(super) struct State {
    address: Option<Address>,
    generation: u64,
    checked_channel: bool,
    checked_reply: bool,
    restrictions: Restrictions,
    pending: Option<(Check, AbortHandle)>,
}

impl State {
    pub(super) fn invalidate(&mut self) {
        if let Some((_, pending)) = self.pending.take() {
            pending.abort();
        }
        self.generation = self.generation.wrapping_add(1);
        self.checked_channel = false;
        self.checked_reply = false;
        self.restrictions = Restrictions::default();
    }

    fn observe(&mut self, address: &Address) {
        if self.address.as_ref() != Some(address) {
            self.invalidate();
            self.address = Some(address.clone());
        }
    }

    fn next_check(&self, address: &Address, channel: bool, reply: bool) -> Option<Check> {
        if self.pending.is_some()
            || !((channel && !self.checked_channel) || (reply && !self.checked_reply))
        {
            return None;
        }
        Some(Check {
            address: address.clone(),
            generation: self.generation,
            reply,
            membership_add: None,
        })
    }

    fn matches(&self, check: &Check) -> bool {
        self.address.as_ref() == Some(&check.address) && self.generation == check.generation
    }
}

fn restriction(access: PostingAccess) -> Option<PostingRestriction> {
    match access {
        PostingAccess::ReadOnly(reason) => Some(reason),
        _ => None,
    }
}

impl Controller {
    fn posting_address(&self) -> Address {
        Address {
            epoch: self.epoch,
            intent: self.intent,
            membership: self.membership_revision,
            selection: self.workspace.selection.clone(),
        }
    }

    pub(super) fn posting_restrictions(&self) -> Restrictions {
        if navigation_is_current(&self.navigation, self.intent)
            && self.posting_access.address.as_ref() == Some(&self.posting_address())
        {
            self.posting_access.restrictions
        } else {
            Restrictions::default()
        }
    }

    pub(super) fn posting_restriction(&self, target: &Destination) -> Option<PostingRestriction> {
        let reply = target.root.is_some();
        if self.workspace.selection.destination(reply).as_ref() != Some(target) {
            return None;
        }
        let restrictions = self.posting_restrictions();
        if reply {
            restrictions.reply
        } else {
            restrictions.channel
        }
    }

    pub(super) fn refresh_posting_access(&mut self, address: Address) {
        if address == self.posting_address() && navigation_is_current(&self.navigation, self.intent)
        {
            self.posting_access.invalidate();
        }
    }

    pub(super) fn maybe_check_posting(&mut self, now: Instant) {
        let address = self.posting_address();
        self.posting_access.observe(&address);
        let Some(room) = address.selection.room.as_deref() else {
            return;
        };
        if !navigation_is_current(&self.navigation, address.intent)
            || self.view_ready.as_ref() != Some(&address.selection)
            || self.view_dirty
            || self.denied.contains_key(room)
            || !self.workspace.rooms.iter().any(|entry| {
                entry.id == room && entry.team_id == address.selection.team && !entry.direct
            })
        {
            return;
        }

        let mut visibility = self.posting_visibility.0.subscribe();
        let sample = visibility.borrow_and_update();
        let Some(visible) = sample
            .as_ref()
            .filter(|visible| visible.stable(&address, now))
        else {
            return;
        };
        let visible_root = address.selection.root.as_deref().filter(|root| {
            visible.reply
                && self.root_post.as_ref().is_some_and(|post| {
                    post.id == *root && post.channel_id == room && post.root_id.is_empty()
                })
        });
        let Some(mut check) =
            self.posting_access
                .next_check(&address, visible.channel, visible_root.is_some())
        else {
            return;
        };
        let Some(client) = self.client.clone() else {
            return;
        };
        let since = visible.since;
        let root = visible_root.map(str::to_owned);
        let room = room.to_owned();
        drop(sample);
        check.membership_add = Some(self.membership_add_stamp(&address.selection.team, &room));
        let ticket = check.clone();
        let handle = self.jobs.spawn(async move {
            let result = tokio::select! {
                biased;
                // Stop the staged request when an overlay, focus loss or
                // navigation retires the visible editor. In particular the
                // optional root GET should not run for a hidden thread.
                _ = visibility.wait_for(|visible| {
                    !visible.as_ref().is_some_and(|visible| visible.address == address && visible.since == since)
                }) => None,
                result = client.channel_posting_access(
                    &address.selection.team, &room, root.as_deref(),
                ) => Some(result),
            };
            Job::PostingAccess(check, result)
        });
        self.posting_access.pending = Some((ticket, handle));
    }

    pub(super) fn complete_posting_access(
        &mut self,
        check: Check,
        access: Option<ChannelPostingAccess>,
    ) {
        if !self.current(check.address.epoch) {
            return;
        }
        let pending = self
            .posting_access
            .pending
            .as_ref()
            .is_some_and(|(current, _)| {
                current.generation == check.generation
                    && current.address == check.address
                    && current.reply == check.reply
            });
        if pending {
            self.posting_access.pending = None;
        }
        // Losing a verified membership is independent of the editor that
        // requested permission. A queued denial must survive a later intent.
        if access
            .as_ref()
            .is_some_and(|result| result.top_level == PostingAccess::MembershipMissing)
        {
            if let Some(room) = check.address.selection.room.as_deref()
                && !self.denied.contains_key(room)
            {
                self.reject_room_membership_with_stamp(
                    room,
                    &check.address.selection.team,
                    Some(check.address.membership),
                    check.membership_add.as_ref(),
                );
            }
            return;
        }
        if !pending
            || !self.posting_access.matches(&check)
            || !navigation_is_current(&self.navigation, self.intent)
            || check.address != self.posting_address()
        {
            return;
        }
        let Some(access) = access else {
            return;
        };
        self.posting_access.checked_channel = true;
        self.posting_access.checked_reply |= check.reply;
        self.posting_access.restrictions.channel = restriction(access.top_level);
        if check.reply {
            self.posting_access.restrictions.reply = access.reply.and_then(restriction);
        }
    }
}

#[cfg(test)]
mod tests;
