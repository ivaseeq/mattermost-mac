use super::{
    Controller, Job, RetainedDraftInput, channel_directory::MembershipAddStamp,
    navigation_is_current,
};
use crate::workspace::{Destination, Draft, Selection};
use mm_client::{Client, Result};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::{sync::oneshot, task::AbortHandle};

pub(crate) type TextResult = Option<(CopyPermit, String)>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TextTicket(u64);

impl TextTicket {
    pub(crate) fn issue() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self(
            NEXT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
                .expect("retained text tickets exhausted"),
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TextUse {
    Preview,
    Copy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RestoreStatus {
    Restored,
    Conflict,
    Unavailable,
    Failed,
}

pub(crate) type RestoreBeforeWrite = oneshot::Sender<oneshot::Sender<bool>>;

pub(crate) enum Action {
    Review(Destination),
    ReviewUnavailable,
    /// Queue the current edit first. After before_write, confirm only if
    /// this editor is unchanged and frozen until the final status.
    Restore {
        review: u64,
        editor_revision: u64,
        before_write: RestoreBeforeWrite,
        reply: oneshot::Sender<RestoreStatus>,
    },
    Close(u64),
    Discard(u64),
    RequestCopy(u64, oneshot::Sender<Option<TextTicket>>),
    ConsumeText(TextUse, TextTicket, oneshot::Sender<TextResult>),
}

#[derive(Clone, Default)]
pub(crate) struct CopyPermit(Arc<Mutex<bool>>);

impl CopyPermit {
    pub(crate) fn write_if_current(&self, write: impl FnOnce() -> bool) -> bool {
        // Keep revocation ordered with the write. The UI never waits for the controller.
        self.0.try_lock().is_ok_and(|revoked| !*revoked && write())
    }

    fn revoke(&self) {
        *self.0.lock().unwrap_or_else(|error| error.into_inner()) = true;
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Panel {
    pub channel: bool,
    pub reply: bool,
    pub unavailable: bool,
    pub review: Option<ReviewView>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ReviewView {
    pub ticket: u64,
    pub destination: Option<Destination>,
    pub content: Content,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Content {
    Checking,
    Unavailable,
    DiscardUnavailable,
    Ready(TextTicket),
}

#[derive(Default)]
pub(super) struct ReviewState {
    pub(super) manual_sign_in: bool,
    next_ticket: u64,
    active: Option<Review>,
}

struct Review {
    ticket: u64,
    remembered_handle: Option<local_state::SessionHandle>,
    intent: u64,
    membership: u64,
    thread_posts: Option<u64>,
    unavailable_posts: Option<u64>,
    selection: Selection,
    target: ReviewTarget,
    result: Option<bool>,
    job: AbortHandle,
    copy_permit: CopyPermit,
    preview_ticket: TextTicket,
    preview_consumed: bool,
    copy_ticket: Option<TextTicket>,
}

pub(super) struct RetainedAddress {
    origin: u64,
    destination: Destination,
}

pub(super) struct RestoreRequest {
    epoch: u64,
    foreground_generation: u64,
    intent: u64,
    membership: u64,
    thread_posts: Option<u64>,
    selection: Selection,
    handle: local_state::SessionHandle,
    active_revision: u64,
    editor_revision: u64,
    review: u64,
    origin: u64,
    retained_revision: u64,
    key: Destination,
    reply: oneshot::Sender<RestoreStatus>,
}

enum ReviewTarget {
    Editor(RetainedAddress),
    Unavailable(Option<RetainedAddress>),
    Discard(RetainedAddress, MembershipAddStamp),
}

impl ReviewTarget {
    fn address(&self) -> Option<&RetainedAddress> {
        match self {
            Self::Editor(address) | Self::Discard(address, _) => Some(address),
            Self::Unavailable(address) => address.as_ref(),
        }
    }

    fn editor_destination(&self) -> Option<&Destination> {
        match self {
            Self::Editor(address) => Some(&address.destination),
            Self::Unavailable(_) | Self::Discard(..) => None,
        }
    }
}

impl Drop for Review {
    fn drop(&mut self) {
        self.copy_permit.revoke();
        self.job.abort();
    }
}

impl Controller {
    fn can_review_retained_drafts(&self) -> bool {
        self.retained_review.manual_sign_in
            && self.session.is_some()
            && self.client.is_some()
            && navigation_is_current(&self.navigation, self.intent)
    }

    fn own_retained_inputs(&self) -> impl DoubleEndedIterator<Item = &RetainedDraftInput> {
        self.retained_draft_inputs
            .iter()
            .filter(|input| self.owns_retained_input(input))
    }

    fn owns_retained_input(&self, input: &RetainedDraftInput) -> bool {
        input.epoch != self.epoch
            && self.session.as_ref().is_some_and(|binding| {
                input
                    .continuity
                    .as_ref()
                    .is_some_and(|proof| proof.confirms(binding))
            })
            && self.client.as_ref().is_some_and(|client| {
                input
                    .binding
                    .matches_identity(client.server(), &client.me().id)
            })
    }

    fn reviewed_input(&self, review: &Review) -> Option<&Draft> {
        let address = review.target.address()?;
        self.own_retained_inputs()
            .find(|input| input.epoch == address.origin)?
            .edits
            .get(&address.destination)
    }

    fn retained_destination_is_visible(&self, destination: &Destination) -> bool {
        let selection = &self.workspace.selection;
        self.view_ready.as_ref() == Some(selection)
            && selection.room.as_ref() == Some(&destination.room)
            && !self.denied.contains_key(&destination.room)
            && destination.root.as_ref().is_none_or(|root| {
                selection.root.as_ref() == Some(root)
                    && self
                        .root_post
                        .as_ref()
                        .is_some_and(|post| &post.id == root && post.channel_id == destination.room)
            })
    }

    fn retained_review_is_current(&self, review: &Review) -> bool {
        self.can_review_retained_drafts()
            && review.remembered_handle.as_ref().is_some_and(|expected| {
                self.session
                    .as_ref()
                    .and_then(super::RuntimeBinding::remembered_handle)
                    == Some(expected)
            })
            && review.intent == self.intent
            && review.membership == self.membership_revision
            && review
                .thread_posts
                .is_none_or(|revision| revision == self.visible_post_revision)
            && review.selection == self.workspace.selection
            && review
                .unavailable_posts
                .is_none_or(|revision| revision == self.post_revision)
            && review
                .target
                .editor_destination()
                .is_none_or(|key| self.retained_destination_is_visible(key))
            && (review.target.address().is_none() || self.reviewed_input(review).is_some())
    }

    pub(super) fn reconcile_retained_drafts(&mut self) {
        if self
            .retained_review
            .active
            .as_ref()
            .is_some_and(|review| !self.retained_review_is_current(review))
        {
            self.retained_review.active = None;
        }
    }

    pub(super) fn retained_draft_action(&mut self, epoch: u64, intent: u64, action: Action) {
        match action {
            Action::Restore {
                review,
                editor_revision,
                before_write,
                reply,
            } => {
                self.start_retained_restore(
                    epoch,
                    intent,
                    review,
                    editor_revision,
                    before_write,
                    reply,
                );
            }
            Action::RequestCopy(ticket, reply) => {
                let _ = reply.send(self.request_retained_copy(epoch, intent, ticket));
            }
            Action::ConsumeText(purpose, ticket, reply) => {
                let _ = reply.send(self.consume_retained_text(epoch, intent, purpose, ticket));
            }
            _ if !self.current(epoch)
                || intent != self.intent
                || !self.can_review_retained_drafts() => {}
            Action::Review(destination) => {
                if !self.retained_destination_is_visible(&destination) {
                    return;
                }
                // Review the newest generation for this destination first.
                // A confirmed discard can uncover the next older generation.
                let origin = self
                    .own_retained_inputs()
                    .rev()
                    .find(|input| input.edits.contains_key(&destination))
                    .map(|input| input.epoch);
                if let Some(origin) = origin {
                    self.start_retained_draft_review(epoch, origin, destination);
                }
            }
            Action::ReviewUnavailable => self.start_unavailable_retained_review(epoch),
            Action::Close(ticket) | Action::Discard(ticket) => {
                let Some(review) = self.retained_review.active.as_ref().filter(|review| {
                    review.ticket == ticket && self.retained_review_is_current(review)
                }) else {
                    return;
                };
                if matches!(action, Action::Close(_)) {
                    self.retained_review.active = None;
                } else if review.result == Some(true) {
                    if matches!(&review.target, ReviewTarget::Unavailable(Some(_))) {
                        self.recheck_retained_discard(epoch);
                    } else {
                        self.discard_reviewed_input();
                    }
                }
            }
        }
    }

    fn empty_restore_editor(&self, key: &Destination, revision: u64) -> bool {
        self.workspace
            .drafts
            .entries
            .get(key)
            .is_some_and(|draft| draft.edit == revision && draft.text.is_empty())
            && !self.workspace.drafts.attempts.contains_key(key)
            && !self.unwritten_edits.contains_key(key)
            && !self.unreadable_drafts.contains(key)
            && self.attachment_ids(key).is_empty()
            && !self.attachment_checks.contains(key)
            && !self.uploads.contains(key)
    }

    fn start_retained_restore(
        &mut self,
        epoch: u64,
        intent: u64,
        review_id: u64,
        editor_revision: u64,
        before_write: RestoreBeforeWrite,
        reply: oneshot::Sender<RestoreStatus>,
    ) {
        let Some(review) = self.retained_review.active.as_ref().filter(|review| {
            self.foreground
                && review.ticket == review_id
                && self.retained_text_is_current(epoch, intent, review)
        }) else {
            let _ = reply.send(RestoreStatus::Unavailable);
            return;
        };
        let (ReviewTarget::Editor(address), Some(client)) = (&review.target, self.client.clone())
        else {
            let _ = reply.send(RestoreStatus::Unavailable);
            return;
        };
        let key = address.destination.clone();
        if !self.empty_restore_editor(&key, editor_revision) {
            let _ = reply.send(RestoreStatus::Conflict);
            return;
        }
        let Some(draft) = self
            .reviewed_input(review)
            .filter(|draft| !draft.text.is_empty())
        else {
            let _ = reply.send(RestoreStatus::Unavailable);
            return;
        };
        let (origin, retained_revision) = (address.origin, draft.edit);
        let Some(handle) = self
            .session
            .as_ref()
            .and_then(super::RuntimeBinding::remembered_handle)
            .cloned()
        else {
            let _ = reply.send(RestoreStatus::Unavailable);
            return;
        };
        let Ok(index) = super::open_sessions().and_then(|sessions| sessions.index()) else {
            let _ = reply.send(RestoreStatus::Failed);
            return;
        };
        if index.active.as_ref() != Some(&handle) {
            let _ = reply.send(RestoreStatus::Unavailable);
            return;
        }
        let request = RestoreRequest {
            epoch,
            foreground_generation: self.receipt_generation,
            intent,
            membership: self.membership_revision,
            thread_posts: key.root.as_ref().map(|_| self.visible_post_revision),
            selection: self.workspace.selection.clone(),
            handle,
            active_revision: index.active_revision,
            editor_revision,
            review: review_id,
            origin,
            retained_revision,
            key,
            reply,
        };
        self.jobs.spawn(async move {
            let access = client
                .verify_draft_location(&request.key.room, request.key.root.as_deref())
                .await
                .map(|location| {
                    if location.room.direct {
                        location.room.team_id.is_empty()
                    } else {
                        !request.selection.team.is_empty()
                            && location.room.team_id == request.selection.team
                    }
                });
            Job::RestoreRetainedDraft(request, before_write, access)
        });
    }

    pub(super) fn complete_retained_restore(
        &mut self,
        mut request: RestoreRequest,
        before_write: RestoreBeforeWrite,
        access: Result<bool>,
    ) {
        let refusal = match access {
            Ok(true) if !request.reply.is_closed() && self.restore_route_is_current(&request) => {
                (!self.empty_restore_editor(&request.key, request.editor_revision))
                    .then_some(RestoreStatus::Conflict)
            }
            Ok(_) => Some(RestoreStatus::Unavailable),
            Err(error) if error.is_unauthorized() => {
                // A credential rejection belongs to the visit that made the
                // request, even if its editor moved or closed meanwhile.
                if self.current_foreground_visit(request.epoch, request.foreground_generation)
                    && self
                        .session
                        .as_ref()
                        .and_then(super::RuntimeBinding::remembered_handle)
                        == Some(&request.handle)
                {
                    self.expired();
                }
                Some(RestoreStatus::Unavailable)
            }
            Err(error) if matches!(error.status(), Some(403 | 404)) => {
                Some(RestoreStatus::Unavailable)
            }
            Err(_) => Some(RestoreStatus::Failed),
        };
        if let Some(status) = refusal {
            let _ = request.reply.send(status);
            return;
        }

        let (authorize, authorization) = oneshot::channel();
        if before_write.send(authorize).is_err() {
            let _ = request.reply.send(RestoreStatus::Unavailable);
            return;
        }
        // Keep the worker responsive to edits, navigation and deactivation
        // while the front end decides whether the editor can be frozen.
        self.jobs.spawn(async move {
            let approved = tokio::select! {
                biased;
                _ = request.reply.closed() => false,
                answer = authorization => answer.unwrap_or(false),
            };
            Job::ConfirmRetainedRestore(request, approved)
        });
    }

    pub(super) fn confirm_retained_restore(&mut self, request: RestoreRequest, approved: bool) {
        let status = if approved && !request.reply.is_closed() {
            self.restore_retained_into_editor(&request)
        } else {
            RestoreStatus::Unavailable
        };
        let _ = request.reply.send(status);
    }

    fn restore_route_is_current(&self, request: &RestoreRequest) -> bool {
        self.foreground
            && self.current(request.epoch)
            && self.intent == request.intent
            && self.can_review_retained_drafts()
            && self.workspace.selection == request.selection
            && self.membership_revision == request.membership
            && request
                .thread_posts
                .is_none_or(|revision| self.visible_post_revision == revision)
            && self
                .session
                .as_ref()
                .and_then(super::RuntimeBinding::remembered_handle)
                == Some(&request.handle)
            && self.retained_review.active.as_ref().is_some_and(|review| {
                review.ticket == request.review && self.retained_review_is_current(review)
            })
            && self.retained_destination_is_visible(&request.key)
    }

    fn restore_retained_into_editor(&mut self, request: &RestoreRequest) -> RestoreStatus {
        use super::runtime::RetainedDraftRestore;
        use crate::draft_io::DraftFence;
        use std::time::Duration;

        if !self.restore_route_is_current(request) {
            return RestoreStatus::Unavailable;
        }
        if !self.empty_restore_editor(&request.key, request.editor_revision) {
            return RestoreStatus::Conflict;
        }
        let fenced = self
            .writer
            .as_ref()
            .and_then(|writer| writer.request_fence())
            .is_some_and(|done| {
                matches!(
                    done.recv_timeout(Duration::from_millis(100)),
                    Ok(DraftFence::Saved)
                )
            });
        if !fenced {
            return RestoreStatus::Failed;
        }
        if request.reply.is_closed() || !self.restore_route_is_current(request) {
            return RestoreStatus::Unavailable;
        }
        if !self.empty_restore_editor(&request.key, request.editor_revision) {
            return RestoreStatus::Conflict;
        }
        let Some((index, input)) = self
            .retained_draft_inputs
            .iter()
            .enumerate()
            .find(|(_, input)| input.epoch == request.origin && self.owns_retained_input(input))
        else {
            return RestoreStatus::Unavailable;
        };
        let Some(draft) = input
            .edits
            .get(&request.key)
            .filter(|draft| draft.edit == request.retained_revision)
        else {
            return RestoreStatus::Conflict;
        };
        let Some(proof) = input.continuity.clone() else {
            return RestoreStatus::Unavailable;
        };
        let text = draft.text.clone();
        let Some(store) = self.store.as_mut() else {
            return RestoreStatus::Failed;
        };
        let Some(next_revision) = request.editor_revision.checked_add(1) else {
            return RestoreStatus::Failed;
        };
        let address = local_state::DraftAddress {
            room_id: request.key.room.clone(),
            root_id: request.key.root.clone(),
        };
        // Every attempt reaches this point only after fresh room access and
        // permission from the exact editor. A receipt restricts retries to
        // confirming the existing file, even if it is now missing.
        let outcome = match input.restore_receipts.get(&request.key) {
            Some(receipt) => proof.confirm_restore(store, receipt),
            None => proof.restore_into_empty(
                &request.handle,
                request.active_revision,
                store,
                &address,
                &text,
            ),
        };
        match outcome {
            Ok(RetainedDraftRestore::Restored) => {}
            Ok(RetainedDraftRestore::DraftOccupied) => return RestoreStatus::Conflict,
            Ok(RetainedDraftRestore::Stale) => return RestoreStatus::Unavailable,
            Ok(RetainedDraftRestore::SyncUnconfirmed(receipt)) => {
                self.retained_draft_inputs[index]
                    .restore_receipts
                    .insert(request.key.clone(), receipt);
                return RestoreStatus::Failed;
            }
            Err(_) => return RestoreStatus::Failed,
        }

        // Read through normal draft storage. Keep the result private until
        // the route and continuity are checked again, even after a successful
        // write. This never feeds the text back into the writer queue.
        let Ok((saved, files, pending)) =
            store.draft_with_pending_send(&address.room_id, address.root_id.as_deref())
        else {
            return RestoreStatus::Failed;
        };
        if saved != text || !files.is_empty() || pending.is_some() {
            return RestoreStatus::Conflict;
        }
        let Ok(current) = super::open_sessions().and_then(|sessions| sessions.index()) else {
            return RestoreStatus::Failed;
        };
        if current.active.as_ref() != Some(&request.handle)
            || current.active_revision != request.active_revision
            || !self.restore_route_is_current(request)
        {
            return RestoreStatus::Unavailable;
        }
        self.workspace.drafts.entries.insert(
            request.key.clone(),
            Draft {
                text: saved,
                edit: next_revision,
            },
        );

        let input = &mut self.retained_draft_inputs[index];
        input.edits.remove(&request.key);
        input.restore_receipts.remove(&request.key);
        if input.edits.is_empty() {
            self.retained_draft_inputs.remove(index);
        }
        self.reconcile_retained_drafts();
        RestoreStatus::Restored
    }

    fn recheck_retained_discard(&mut self, epoch: u64) {
        let (Some(client), Some(review)) =
            (self.client.clone(), self.retained_review.active.as_ref())
        else {
            return;
        };
        let ReviewTarget::Unavailable(Some(address)) = &review.target else {
            return;
        };
        let address = RetainedAddress {
            origin: address.origin,
            destination: address.destination.clone(),
        };
        let destination = address.destination.clone();
        let ticket = review.ticket;
        let stamp = self.membership_add_stamp_for_room(&destination.room);
        let review = self.retained_review.active.as_mut().unwrap();
        review.target = ReviewTarget::Discard(address, stamp);
        review.result = None;
        review.job = self.jobs.spawn(async move {
            let result = match client
                .require_draft_location_access(&destination.room, destination.root.as_deref())
                .await
            {
                Ok(()) => Ok(false),
                Err(error) if matches!(error.status(), Some(403 | 404)) => Ok(true),
                Err(error) => Err(error),
            };
            Job::RetainedDraft(epoch, ticket, result)
        });
    }

    fn discard_reviewed_input(&mut self) {
        let Some(review) = self.retained_review.active.take() else {
            return;
        };
        let Some(address) = review.target.address() else {
            return;
        };
        if let Some(index) = self
            .retained_draft_inputs
            .iter()
            .position(|input| input.epoch == address.origin)
        {
            let input = &mut self.retained_draft_inputs[index];
            input.edits.remove(&address.destination);
            input.restore_receipts.remove(&address.destination);
            if input.edits.is_empty() {
                self.retained_draft_inputs.remove(index);
            }
        }
    }

    fn retained_text_is_current(&self, epoch: u64, intent: u64, review: &Review) -> bool {
        self.current(epoch)
            && intent == self.intent
            && review.result == Some(true)
            && review.target.editor_destination().is_some()
            && self.retained_review_is_current(review)
    }

    fn request_retained_copy(
        &mut self,
        epoch: u64,
        intent: u64,
        review_id: u64,
    ) -> Option<TextTicket> {
        let review = self.retained_review.active.as_ref()?;
        if review.ticket != review_id
            || !review.preview_consumed
            || !self.retained_text_is_current(epoch, intent, review)
        {
            return None;
        }
        let ticket = TextTicket::issue();
        self.retained_review.active.as_mut()?.copy_ticket = Some(ticket);
        Some(ticket)
    }

    fn consume_retained_text(
        &mut self,
        epoch: u64,
        intent: u64,
        purpose: TextUse,
        ticket: TextTicket,
    ) -> TextResult {
        let review = self.retained_review.active.as_mut()?;
        match purpose {
            TextUse::Preview if review.preview_ticket == ticket && !review.preview_consumed => {
                review.preview_consumed = true;
            }
            TextUse::Copy if review.copy_ticket == Some(ticket) => review.copy_ticket = None,
            _ => return None,
        }
        let review = self.retained_review.active.as_ref()?;
        if !self.retained_text_is_current(epoch, intent, review) {
            return None;
        }
        let draft = self.reviewed_input(review)?;
        Some((review.copy_permit.clone(), draft.text.clone()))
    }

    fn start_retained_draft_review(&mut self, epoch: u64, origin: u64, destination: Destination) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let selection = self.workspace.selection.clone();
        let checked = destination.clone();
        let team = selection.team.clone();
        self.retained_review.next_ticket = self.retained_review.next_ticket.wrapping_add(1);
        let ticket = self.retained_review.next_ticket;
        let job = self.jobs.spawn(async move {
            let result = client
                .verify_draft_location(&checked.room, checked.root.as_deref())
                .await
                .map(|location| {
                    if location.room.direct {
                        location.room.team_id.is_empty()
                    } else {
                        !team.is_empty() && location.room.team_id == team
                    }
                });
            Job::RetainedDraft(epoch, ticket, result)
        });
        self.retained_review.active = Some(Review {
            ticket,
            remembered_handle: self
                .session
                .as_ref()
                .and_then(super::RuntimeBinding::remembered_handle)
                .cloned(),
            intent: self.intent,
            membership: self.membership_revision,
            thread_posts: destination
                .root
                .as_ref()
                .map(|_| self.visible_post_revision),
            unavailable_posts: None,
            selection,
            target: ReviewTarget::Editor(RetainedAddress {
                origin,
                destination,
            }),
            result: None,
            job,
            copy_permit: CopyPermit::default(),
            preview_ticket: TextTicket::issue(),
            preview_consumed: false,
            copy_ticket: None,
        });
    }

    fn start_unavailable_retained_review(&mut self, epoch: u64) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let mut candidates = HashMap::new();
        for input in self.own_retained_inputs() {
            for destination in input.edits.keys() {
                candidates
                    .entry(destination.clone())
                    .and_modify(|origin| *origin = None)
                    .or_insert(Some(input.epoch));
            }
        }
        if candidates.is_empty() {
            return;
        }
        self.retained_review.next_ticket = self.retained_review.next_ticket.wrapping_add(1);
        let ticket = self.retained_review.next_ticket;
        let job = self.jobs.spawn(async move {
            Job::UnavailableRetainedDraft(
                epoch,
                ticket,
                unique_unavailable(&client, candidates).await,
            )
        });
        self.retained_review.active = Some(Review {
            ticket,
            remembered_handle: self
                .session
                .as_ref()
                .and_then(super::RuntimeBinding::remembered_handle)
                .cloned(),
            intent: self.intent,
            membership: self.membership_revision,
            thread_posts: None,
            unavailable_posts: Some(self.post_revision),
            selection: self.workspace.selection.clone(),
            target: ReviewTarget::Unavailable(None),
            result: None,
            job,
            copy_permit: CopyPermit::default(),
            preview_ticket: TextTicket::issue(),
            preview_consumed: false,
            copy_ticket: None,
        });
    }

    pub(super) fn complete_retained_draft(
        &mut self,
        epoch: u64,
        ticket: u64,
        result: Result<bool>,
    ) {
        if !self.current(epoch)
            || !self.retained_review.active.as_ref().is_some_and(|review| {
                review.ticket == ticket
                    && matches!(
                        &review.target,
                        ReviewTarget::Editor(_) | ReviewTarget::Discard(..)
                    )
                    && self.retained_review_is_current(review)
            })
        {
            return;
        }
        if result.as_ref().is_err_and(|error| error.is_unauthorized()) {
            self.expired();
        } else if let Some(review) = &mut self.retained_review.active {
            if let ReviewTarget::Discard(_, stamp) = &review.target {
                if stamp.is_current() && matches!(result, Ok(true)) {
                    self.discard_reviewed_input();
                } else {
                    self.retained_review.active = None;
                }
            } else {
                review.result = Some(matches!(result, Ok(true)));
            }
        }
    }

    pub(super) fn complete_unavailable_retained_review(
        &mut self,
        epoch: u64,
        ticket: u64,
        result: Result<Option<RetainedAddress>>,
    ) {
        if !self.current(epoch)
            || !self.retained_review.active.as_ref().is_some_and(|review| {
                review.ticket == ticket
                    && matches!(&review.target, ReviewTarget::Unavailable(None))
                    && self.retained_review_is_current(review)
            })
        {
            return;
        }
        if result.as_ref().is_err_and(|error| error.is_unauthorized()) {
            self.expired();
        } else if let Some(review) = &mut self.retained_review.active {
            let address = result.ok().flatten();
            review.result = Some(address.is_some());
            review.target = ReviewTarget::Unavailable(address);
        }
    }

    pub(super) fn retained_draft_panel(&self) -> Panel {
        if !self.can_review_retained_drafts() {
            return Panel::default();
        }
        let available = |reply| {
            self.workspace
                .selection
                .destination(reply)
                .is_some_and(|key| {
                    self.retained_destination_is_visible(&key)
                        && self
                            .own_retained_inputs()
                            .any(|input| input.edits.contains_key(&key))
                })
        };
        let review = self.retained_review.active.as_ref().and_then(|review| {
            if !self.retained_review_is_current(review) {
                return None;
            }
            Some(ReviewView {
                ticket: review.ticket,
                destination: review.target.editor_destination().cloned(),
                content: match review.result {
                    None => Content::Checking,
                    Some(false) => Content::Unavailable,
                    Some(true) if review.target.editor_destination().is_none() => {
                        Content::DiscardUnavailable
                    }
                    Some(true) => Content::Ready(review.preview_ticket),
                },
            })
        });
        Panel {
            channel: available(false),
            reply: available(true),
            unavailable: self.own_retained_inputs().next().is_some(),
            review,
        }
    }
}

async fn unique_unavailable(
    client: &Client,
    candidates: HashMap<Destination, Option<u64>>,
) -> Result<Option<RetainedAddress>> {
    let mut found = None;
    for (destination, origin) in candidates {
        match client
            .require_draft_location_access(&destination.room, destination.root.as_deref())
            .await
        {
            Ok(_) => {}
            Err(error) if matches!(error.status(), Some(403 | 404)) => {
                // Different generations at one inaccessible address are ambiguous too.
                let Some(origin) = origin.filter(|_| found.is_none()) else {
                    return Ok(None);
                };
                found = Some(RetainedAddress {
                    origin,
                    destination,
                });
            }
            Err(error) => return Err(error),
        }
    }
    Ok(found)
}

#[cfg(test)]
pub(crate) mod tests {
    #[path = "restore_callback_test.rs"]
    mod restore_callback;

    use super::*;

    pub(crate) struct RetainedDeliveryFixture {
        controller: Controller,
        profile: super::super::send_tests::credentials::SharedProfile,
        original: local_state::SessionHandle,
    }

    impl RetainedDeliveryFixture {
        pub(crate) async fn new() -> Self {
            Self::with_server().await.1
        }

        async fn with_server() -> (tokio::net::TcpListener, Self) {
            use crate::controller::{
                runtime::{RetainedContinuity, fixture_remembered_binding},
                send_tests::{credentials, logout_fixture},
            };

            let (server, client) = logout_fixture(false).await;
            let original = test_handle(1);
            let profile = credentials::SharedProfile::new(vec![(
                original.clone(),
                credentials::verified(&client),
            )]);
            let controller = profile
                .scope(async {
                    let binding = fixture_remembered_binding(&client, &original);
                    let destination = Destination {
                        room: "room".into(),
                        root: None,
                    };
                    let mut controller = Controller {
                        epoch: 2,
                        session: Some(binding.clone()),
                        client: Some(client),
                        retained_draft_inputs: vec![RetainedDraftInput {
                            restore_receipts: HashMap::new(),
                            continuity: RetainedContinuity::capture(&binding),
                            binding,
                            epoch: 1,
                            edits: HashMap::from([(
                                destination.clone(),
                                Draft {
                                    edit: 3,
                                    text: "held input".into(),
                                },
                            )]),
                        }],
                        ..Controller::default()
                    };
                    controller
                        .workspace
                        .selection
                        .room(Some(destination.room.clone()));
                    controller.view_ready = Some(controller.workspace.selection.clone());
                    controller.retained_review.manual_sign_in = true;
                    controller.retained_review.active = Some(Review {
                        ticket: 5,
                        remembered_handle: Some(original.clone()),
                        intent: controller.intent,
                        membership: controller.membership_revision,
                        thread_posts: None,
                        unavailable_posts: None,
                        selection: controller.workspace.selection.clone(),
                        target: ReviewTarget::Editor(RetainedAddress {
                            origin: 1,
                            destination,
                        }),
                        result: Some(true),
                        job: tokio::spawn(std::future::pending::<()>()).abort_handle(),
                        copy_permit: CopyPermit::default(),
                        preview_ticket: TextTicket::issue(),
                        preview_consumed: false,
                        copy_ticket: None,
                    });
                    controller
                })
                .await;
            (
                server,
                Self {
                    controller,
                    profile,
                    original,
                },
            )
        }

        pub(crate) async fn ready(&self) -> Panel {
            self.profile
                .scope(async { self.controller.retained_draft_panel() })
                .await
        }

        pub(crate) async fn command(&mut self, command: crate::Command) {
            self.profile
                .scope(async { self.controller.command(command) })
                .await;
        }

        pub(crate) async fn sign_out_in_other_instance(&self) {
            use crate::controller::{send_tests::credentials, session_binding::Catalog};
            let handle = self.original.clone();
            let client = self.controller.client.as_ref().unwrap();
            let server = client.server().to_owned();
            let user = client.me().id.clone();
            assert_eq!(
                self.profile
                    .spawn(async move {
                        credentials::FakeCatalog
                            .sign_out(&handle, &server, &user)
                            .unwrap()
                    })
                    .await
                    .unwrap(),
                local_state::SessionRemoval::Removed
            );
        }
    }

    #[derive(Clone, Copy)]
    enum RestoreCase {
        Empty,
        EmptyReply,
        NewEdit,
        ForeignDraft,
        AmbiguousWrite(RestoreRetry),
        StaleActivation,
        Denied,
        WrongTeam,
        WrongRoot,
        EditWhileWaiting,
        RefusedWrite,
        ClosedPermission,
    }

    #[derive(Clone, Copy)]
    enum RestoreRetry {
        Confirm,
        Changed,
        Missing,
        Denied,
    }

    #[tokio::test]
    async fn retained_restore_reloads_the_empty_editor_without_a_text_reply() {
        exercise_retained_restore(RestoreCase::Empty).await;
    }

    #[tokio::test]
    async fn retained_restore_reloads_the_empty_reply_without_touching_the_channel() {
        exercise_retained_restore(RestoreCase::EmptyReply).await;
    }

    #[tokio::test]
    async fn retained_restore_preserves_new_edits_and_existing_drafts() {
        exercise_retained_restore(RestoreCase::NewEdit).await;
        exercise_retained_restore(RestoreCase::ForeignDraft).await;
    }

    #[tokio::test]
    async fn retained_restore_rejects_stale_activation_and_denied_access() {
        exercise_retained_restore(RestoreCase::StaleActivation).await;
        exercise_retained_restore(RestoreCase::Denied).await;
    }

    #[tokio::test]
    async fn retained_restore_rejects_mismatched_team_and_thread_root() {
        exercise_retained_restore(RestoreCase::WrongTeam).await;
        exercise_retained_restore(RestoreCase::WrongRoot).await;
    }

    #[tokio::test]
    async fn retained_restore_keeps_the_source_when_rename_precedes_an_error() {
        exercise_retained_restore(RestoreCase::AmbiguousWrite(RestoreRetry::Confirm)).await;
    }

    #[tokio::test]
    async fn retained_restore_retry_preserves_replaced_or_missing_drafts() {
        exercise_retained_restore(RestoreCase::AmbiguousWrite(RestoreRetry::Changed)).await;
        exercise_retained_restore(RestoreCase::AmbiguousWrite(RestoreRetry::Missing)).await;
    }

    #[tokio::test]
    async fn retained_restore_retry_checks_fresh_membership() {
        exercise_retained_restore(RestoreCase::AmbiguousWrite(RestoreRetry::Denied)).await;
    }

    #[tokio::test]
    async fn retained_restore_rechecks_editor_after_ui_continuation() {
        exercise_retained_restore(RestoreCase::EditWhileWaiting).await;
    }

    #[tokio::test]
    async fn retained_restore_rejects_missing_or_denied_ui_permission() {
        exercise_retained_restore(RestoreCase::RefusedWrite).await;
        exercise_retained_restore(RestoreCase::ClosedPermission).await;
    }

    async fn exercise_retained_restore(case: RestoreCase) {
        use crate::controller::{
            runtime::fixture_remembered_binding,
            send_tests::{credentials, finish, request_with_headers},
            session_binding::Catalog,
        };
        use tokio::io::AsyncWriteExt;

        let (listener, mut fixture) = RetainedDeliveryFixture::with_server().await;
        tokio::time::timeout(std::time::Duration::from_secs(5), fixture.profile.scope(async {
            let controller = &mut fixture.controller;
            let key = Destination {
                room: "room".into(),
                root: matches!(case, RestoreCase::WrongRoot | RestoreCase::EmptyReply).then(|| "root".into()),
            };
            let client = controller.client.clone().unwrap();
            assert!(credentials::FakeCatalog.set_active(&fixture.original).unwrap());
            let binding = fixture_remembered_binding(&client, &fixture.original);
            controller.managed_runtime = true;
            controller.install_authenticated(&super::super::open_sessions().unwrap(), client.clone(), binding, true);
            controller.workspace.selection.team = "team".into();
            controller.workspace.known_rooms.insert(key.room.clone());
            if let Some(root) = &key.root {
                controller.workspace.selection.thread(Some(root.clone()));
                controller.root_post = Some(crate::controller::tests::history_post(root, 1, &key.room));
                let edits = &mut controller.retained_draft_inputs[0].edits;
                let held = edits.remove(&Destination { room: key.room.clone(), root: None }).unwrap();
                edits.insert(key.clone(), held);
                let review = controller.retained_review.active.as_mut().unwrap();
                review.target = ReviewTarget::Editor(RetainedAddress { origin: 1, destination: key.clone() });
                review.thread_posts = Some(controller.visible_post_revision);
            }
            controller.view_ready = Some(controller.workspace.selection.clone());
            controller.retained_review.active.as_mut().unwrap().selection = controller.workspace.selection.clone();
            controller.ensure_draft(&key);
            if matches!(case, RestoreCase::EmptyReply) {
                let channel = Destination { room: key.room.clone(), root: None };
                controller.ensure_draft(&channel);
                controller.command(crate::Command::Edit(controller.epoch, channel, Draft {
                    text: "neighboring channel input".into(), edit: 1,
                }));
            }
            let (reply, mut result) = oneshot::channel();
            let (before_write, mut permission) = oneshot::channel();
            controller.command(crate::Command::RetainedDraft(
                controller.epoch, controller.intent,
                Action::Restore { review: 5, editor_revision: 0, before_write, reply },
            ));

            let team = if matches!(case, RestoreCase::WrongTeam) { "neighbor" } else { "team" };
            answer_restore_request(&listener, "/channels/room", "200 OK", restore_room(team)).await;
            let expected = match case {
                RestoreCase::Empty | RestoreCase::EmptyReply => RestoreStatus::Restored,
                RestoreCase::NewEdit => {
                    controller.command(crate::Command::Edit(controller.epoch, key.clone(), Draft {
                        text: "new editor text".into(),
                        edit: 1,
                    }));
                    RestoreStatus::Conflict
                }
                RestoreCase::ForeignDraft => {
                    credentials::FakeCatalog.open_local_state(&fixture.original, client.server(), &client.me().id)
                        .unwrap().unwrap().set_draft(&key.room, None, "saved by another instance").unwrap();
                    RestoreStatus::Conflict
                }
                RestoreCase::AmbiguousWrite(_) => {
                    fixture.profile.fail_next_restore_after_write();
                    RestoreStatus::Failed
                }
                RestoreCase::StaleActivation => {
                    controller.foreground = false;
                    RestoreStatus::Unavailable
                }
                RestoreCase::EditWhileWaiting => RestoreStatus::Conflict,
                RestoreCase::Denied | RestoreCase::WrongTeam | RestoreCase::WrongRoot
                | RestoreCase::RefusedWrite | RestoreCase::ClosedPermission => RestoreStatus::Unavailable,
            };
            if matches!(case, RestoreCase::WrongRoot) {
                let (mut post, _) = listener.accept().await.unwrap();
                let (headers, _) = request_with_headers(&mut post).await;
                assert!(headers.starts_with("GET /chat/api/v4/posts/root "));
                let body = r#"{"id":"different-root","channel_id":"room","user_id":"isolated-user","message":"fixture","create_at":1}"#;
                post.write_all(format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                ).as_bytes()).await.unwrap();
            } else {
                if let Some(root) = &key.root {
                    answer_restore_request(&listener, &format!("/posts/{root}"), "200 OK", serde_json::json!({
                        "id": root, "channel_id": key.room, "user_id": client.me().id, "message": "fixture", "create_at": 1,
                    })).await;
                }
                answer_restore_membership(&listener, &client.me().id, matches!(case, RestoreCase::Denied)).await;
            }
            finish(controller).await;
            if let Ok(permit) = permission.try_recv() {
                assert!(matches!(result.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
                match case {
                    RestoreCase::EditWhileWaiting => {
                        controller.command(crate::Command::Edit(controller.epoch, key.clone(), Draft {
                            text: "new editor text".into(),
                            edit: 1,
                        }));
                        permit.send(true).unwrap();
                    }
                    RestoreCase::RefusedWrite => permit.send(false).unwrap(),
                    RestoreCase::ClosedPermission => drop(permit),
                    _ => permit.send(true).unwrap(),
                }
                finish(controller).await;
            }
            assert_eq!(result.await.unwrap(), expected);
            assert!(controller.writer.as_ref().unwrap().fence());
            let store = controller.store.as_ref().unwrap();
            assert!(store.pending_sends().unwrap().is_empty());
            if matches!(case, RestoreCase::Empty) {
                assert!(controller.retained_draft_inputs.is_empty());
                assert_eq!(controller.snapshot().draft, Draft { text: "held input".into(), edit: 1 });
                assert_eq!(store.try_draft(&key.room, None).unwrap(), "held input");
            } else if matches!(case, RestoreCase::EmptyReply) {
                assert!(controller.retained_draft_inputs.is_empty());
                let view = controller.snapshot();
                assert_eq!(view.reply_draft, Draft { text: "held input".into(), edit: 1 });
                assert_eq!(view.draft.text, "neighboring channel input");
                assert_eq!(store.try_draft(&key.room, key.root.as_deref()).unwrap(), "held input");
                assert_eq!(store.try_draft(&key.room, None).unwrap(), "neighboring channel input");
                assert!(controller.jobs.is_empty());
                assert!(matches!(
                    listener.into_std().unwrap().accept(),
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
                ), "Restore must not send a message POST");
                return;
            } else {
                assert_eq!(controller.retained_draft_inputs[0].edits[&key].text, "held input");
                let (editor, disk) = match case {
                    RestoreCase::NewEdit | RestoreCase::EditWhileWaiting => ("new editor text", "new editor text"),
                    RestoreCase::ForeignDraft => ("", "saved by another instance"),
                    RestoreCase::AmbiguousWrite(_) => ("", "held input"),
                    _ => ("", ""),
                };
                let view = controller.snapshot();
                let draft = if key.root.is_some() { view.reply_draft } else { view.draft };
                assert_eq!(draft.text, editor);
                assert_eq!(store.try_draft(&key.room, key.root.as_deref()).unwrap(), disk);
            }
            if let RestoreCase::AmbiguousWrite(retry) = case {
                assert!(controller.retained_draft_inputs[0].restore_receipts.contains_key(&key));
                let (expected, disk) = match retry {
                    RestoreRetry::Confirm => (RestoreStatus::Restored, "held input"),
                    RestoreRetry::Changed => (RestoreStatus::Conflict, "newer disk edit"),
                    RestoreRetry::Missing => (RestoreStatus::Conflict, ""),
                    RestoreRetry::Denied => (RestoreStatus::Unavailable, "held input"),
                };
                if matches!(retry, RestoreRetry::Changed | RestoreRetry::Missing) {
                    credentials::FakeCatalog.open_local_state(&fixture.original, client.server(), &client.me().id)
                        .unwrap().unwrap().set_draft(&key.room, None, disk).unwrap();
                }

                let retries = if matches!(retry, RestoreRetry::Confirm) {
                    fixture.profile.fail_next_restore_after_write();
                    &[RestoreStatus::Failed, RestoreStatus::Restored][..]
                } else {
                    std::slice::from_ref(&expected)
                };
                for &retry_result in retries {
                    let (reply, result) = oneshot::channel();
                    let (before_write, mut permission) = oneshot::channel();
                    controller.command(crate::Command::RetainedDraft(
                        controller.epoch, controller.intent,
                        Action::Restore { review: 5, editor_revision: 0, before_write, reply },
                    ));
                    let denied = matches!(retry, RestoreRetry::Denied);
                    answer_restore_request(&listener, "/channels/room", "200 OK", restore_room("team")).await;
                    answer_restore_membership(&listener, &client.me().id, denied).await;
                    finish(controller).await;
                    if denied {
                        assert!(matches!(permission.try_recv(), Err(oneshot::error::TryRecvError::Closed)));
                    } else {
                        permission.try_recv().unwrap().send(true).unwrap();
                        finish(controller).await;
                    }
                    assert_eq!(result.await.unwrap(), retry_result);
                    if retry_result == RestoreStatus::Failed {
                        let retained = &controller.retained_draft_inputs[0];
                        assert!(retained.restore_receipts.contains_key(&key));
                        assert_eq!(retained.edits[&key].text, "held input");
                        assert!(controller.snapshot().draft.text.is_empty());
                    }
                }
                if matches!(retry, RestoreRetry::Confirm) {
                    assert!(controller.retained_draft_inputs.is_empty());
                    assert_eq!(controller.snapshot().draft, Draft { text: "held input".into(), edit: 1 });
                } else {
                    let retained = &controller.retained_draft_inputs[0];
                    assert!(retained.restore_receipts.contains_key(&key));
                    assert_eq!(retained.edits[&key].text, "held input");
                    assert!(controller.snapshot().draft.text.is_empty());
                }
                let store = controller.store.as_ref().unwrap();
                assert_eq!(store.try_draft(&key.room, None).unwrap(), disk);
                assert!(store.pending_sends().unwrap().is_empty());
                assert!(controller.jobs.is_empty());
                let listener = listener.into_std().unwrap();
                assert!(matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock));
            }
        })).await.unwrap();
    }

    #[tokio::test]
    async fn restore_401_retires_the_current_visit_and_keeps_its_last_edit() {
        exercise_restore_401(None, None).await;
    }

    #[tokio::test]
    async fn restore_401_from_a1_preserves_b_and_a2() {
        for target in [
            NextRestoreVisit::OtherAccount,
            NextRestoreVisit::Replacement,
            NextRestoreVisit::Return,
        ] {
            exercise_restore_401(Some(target), None).await;
        }
    }

    #[tokio::test]
    async fn reply_restore_401_preserves_both_editors_and_the_other_account_outbox() {
        for next in [
            None,
            Some(NextRestoreVisit::OtherAccount),
            Some(NextRestoreVisit::Replacement),
        ] {
            exercise_restore_401(next, Some("root")).await;
        }
    }

    #[derive(Clone, Copy)]
    enum NextRestoreVisit {
        OtherAccount,
        Replacement,
        Return,
    }

    async fn exercise_restore_401(next: Option<NextRestoreVisit>, root: Option<&str>) {
        use crate::controller::{
            runtime::fixture_remembered_binding,
            send_tests::{credentials, finish, logout_fixture, request_with_headers},
            session_binding::Catalog,
        };
        use tokio::io::AsyncWriteExt;

        const LATEST: &str = "last A1 editor input";
        const NEXT: &str = "new visit input";
        const CHANNEL_TEXT: &str = "neighboring channel input";
        const OTHER_CHANNEL: &str = "B neighboring channel input";
        let (listener, mut fixture) = RetainedDeliveryFixture::with_server().await;
        let (other_listener, other_client) = logout_fixture(false).await;
        tokio::time::timeout(std::time::Duration::from_secs(5), fixture.profile.scope(async {
            let controller = &mut fixture.controller;
            let channel = Destination { room: "room".into(), root: None };
            let key = Destination { room: channel.room.clone(), root: root.map(str::to_owned) };
            let client = controller.client.clone().unwrap();
            let a1 = &fixture.original;
            assert!(credentials::FakeCatalog.set_active(a1).unwrap());
            let binding = fixture_remembered_binding(&client, a1);
            controller.managed_runtime = true;
            controller.install_authenticated(&super::super::open_sessions().unwrap(), client.clone(), binding, true);
            controller.workspace.selection.team = "team".into();
            controller.workspace.known_rooms.insert(key.room.clone());
            if let Some(root) = root {
                controller.workspace.selection.thread(Some(root.into()));
                controller.root_post = Some(crate::controller::tests::history_post(root, 1, &key.room));
                let edits = &mut controller.retained_draft_inputs[0].edits;
                let held = edits.remove(&channel).unwrap();
                edits.insert(key.clone(), held);
                controller.ensure_draft(&channel);
                controller.command(crate::Command::Edit(controller.epoch, channel.clone(), Draft {
                    text: CHANNEL_TEXT.into(), edit: 1,
                }));
            }
            controller.view_ready = Some(controller.workspace.selection.clone());
            let review = controller.retained_review.active.as_mut().unwrap();
            review.selection = controller.workspace.selection.clone();
            review.thread_posts = root.map(|_| controller.visible_post_revision);
            review.target = ReviewTarget::Editor(RetainedAddress { origin: 1, destination: key.clone() });
            controller.ensure_draft(&key);
            assert!(controller.foreground && controller.snapshot().signed_in);
            *controller.slot.lock().unwrap() = Some((client.clone(), controller.epoch));
            let epoch = controller.epoch;
            let (reply, result) = oneshot::channel();
            let (before_write, mut permission) = oneshot::channel();
            controller.command(crate::Command::RetainedDraft(
                epoch, controller.intent,
                Action::Restore { review: 5, editor_revision: 0, before_write, reply },
            ));
            answer_restore_request(&listener, "/channels/room", "200 OK", restore_room("team")).await;
            if let Some(root) = root {
                answer_restore_request(&listener, &format!("/posts/{root}"), "200 OK", serde_json::json!({
                    "id": root, "channel_id": key.room, "user_id": client.me().id, "message": "fixture", "create_at": 1,
                })).await;
            }
            let (mut member, _) = listener.accept().await.unwrap();
            let (request, _) = request_with_headers(&mut member).await;
            assert!(request.starts_with(&format!("GET /chat/api/v4/channels/room/members/{} ", client.me().id)));
            controller.command(crate::Command::Edit(epoch, key.clone(), Draft { text: LATEST.into(), edit: 1 }));

            let previews = next.is_none().then(|| {
                use crate::notifications::{tests::CheckedPreview, AccessRevision};
                let a = CheckedPreview::hold(controller.snapshot(), controller.slot.clone(), &client);
                let b_slot = super::super::ClientSlot::default();
                *b_slot.lock().unwrap() = Some((other_client.clone(), epoch));
                let b = CheckedPreview::hold(super::super::Snapshot {
                    signed_in: true,
                    epoch,
                    server: other_client.server().into(),
                    account: other_client.me().username.clone(),
                    notification_access: Some(AccessRevision::default()),
                    ..Default::default()
                }, b_slot, &other_client);
                (a, b)
            });

            let selected = if let Some(next) = next {
                // Capture A1's final queued edit at the handoff. The held HTTP
                // request still completes on A1's controller.
                assert!(controller.writer.as_ref().unwrap().fence());
                controller.foreground = false;
                controller.receipt_generation += 1;
                match next {
                    NextRestoreVisit::OtherAccount => {
                        let b: local_state::SessionHandle = serde_json::from_value(serde_json::json!({
                            "account": "2".repeat(64), "generation": "1".repeat(64),
                        })).unwrap();
                        let saved = credentials::verified(&other_client);
                        fixture.profile.remember_after_expiry(b.clone(), saved);
                        Some((b, other_client.clone()))
                    }
                    NextRestoreVisit::Replacement => {
                        assert_eq!(credentials::FakeCatalog.forget(a1).unwrap(), local_state::SessionRemoval::Removed);
                        let a2 = test_handle(2);
                        fixture.profile.remember_after_expiry(a2.clone(), credentials::verified(&client));
                        Some((a2, client.clone()))
                    }
                    NextRestoreVisit::Return => {
                        controller.foreground = true;
                        controller.command(crate::Command::Edit(epoch, key.clone(), Draft { text: NEXT.into(), edit: 2 }));
                        Some((a1.clone(), client.clone()))
                    }
                }
            } else {
                // Closing Review does not change the credential that got 401.
                controller.retained_review.active = None;
                None
            };
            let other_pending = local_state::PendingSend {
                pending_id: "b-uncertain-restore-control".into(),
                channel_id: key.room.clone(),
                root_id: key.root.clone(),
                body: "B pending send".into(),
                file_ids: Vec::new(),
            };
            let mut selected_store = selected.as_ref().map(|(handle, selected_client)| {
                assert!(credentials::FakeCatalog.set_active(handle).unwrap());
                let mut store = credentials::FakeCatalog.open_local_state(handle, selected_client.server(), &selected_client.me().id)
                    .unwrap().unwrap();
                if !matches!(next, Some(NextRestoreVisit::Return)) {
                    store.set_draft(&key.room, root, NEXT).unwrap();
                }
                if matches!(next, Some(NextRestoreVisit::OtherAccount)) {
                    if root.is_some() {
                        store.set_draft(&channel.room, None, OTHER_CHANNEL).unwrap();
                    }
                    store.record_send(&other_pending).unwrap();
                    assert_eq!(store.pending_sends().unwrap(), [other_pending.clone()]);
                }
                store
            });
            member.write_all(b"HTTP/1.1 401 Unauthorized\r\nConnection: close\r\nContent-Length: 2\r\n\r\n{}").await.unwrap();
            drop(member);
            finish(controller).await;
            assert_eq!(result.await.unwrap(), RestoreStatus::Unavailable);
            assert!(matches!(permission.try_recv(), Err(oneshot::error::TryRecvError::Closed)));
            // Both previews already passed their client-slot check before the
            // 401. Release them before publishing a replacement snapshot.
            if let Some((a, b)) = previews {
                assert_eq!(a.deliver(), 0);
                assert_eq!(b.deliver(), 1);
            }

            let index = credentials::FakeCatalog.index().unwrap();
            if let Some((handle, _)) = selected {
                assert_eq!(index.active.as_ref(), Some(&handle));
                assert_eq!(controller.epoch, epoch);
                assert!(controller.snapshot().signed_in);
                assert!(controller.expired_draft_writes.is_none());
                assert!(controller.writer.as_ref().unwrap().fence());
                let store = selected_store.take().unwrap();
                assert_eq!(store.try_draft(&key.room, root).unwrap(), NEXT);
                if matches!(next, Some(NextRestoreVisit::OtherAccount)) {
                    assert_eq!(store.pending_sends().unwrap(), [other_pending]);
                    if root.is_some() {
                        assert_eq!(store.try_draft(&channel.room, None).unwrap(), OTHER_CHANNEL);
                    }
                    let a = controller.store.as_ref().unwrap();
                    assert_eq!(a.try_draft(&key.room, root).unwrap(), LATEST);
                    assert!(a.pending_sends().unwrap().is_empty());
                    if root.is_some() {
                        assert_eq!(a.try_draft(&channel.room, None).unwrap(), CHANNEL_TEXT);
                    }
                } else {
                    assert!(store.pending_sends().unwrap().is_empty());
                }
            } else {
                assert!(!index.profiles.contains(a1));
                assert!(!controller.snapshot().signed_in);
                assert!(controller.slot.lock().unwrap().is_none());
                assert!(controller.epoch > epoch);
                let writes = controller.expired_draft_writes.as_ref().unwrap();
                assert!(writes.writer.as_ref().unwrap().fence());
                let store = writes.store.as_ref().unwrap();
                assert_eq!(store.try_draft(&key.room, root).unwrap(), LATEST);
                if root.is_some() {
                    assert_eq!(store.try_draft(&channel.room, None).unwrap(), CHANNEL_TEXT);
                }
                assert!(store.pending_sends().unwrap().is_empty());
            }
            assert_eq!(controller.retained_draft_inputs[0].edits[&key].text, "held input");
            assert!(controller.jobs.is_empty(), "unexpected work after the Restore refusal");
        })).await.unwrap();
        for server in [listener, other_listener] {
            assert!(
                matches!(
                    server.into_std().unwrap().accept(),
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
                ),
                "Restore must not send a message POST to either account"
            );
        }
    }

    fn restore_room(team: &str) -> serde_json::Value {
        serde_json::json!({"id":"room", "team_id":team, "type":"P", "name":"private", "display_name":"Private"})
    }

    async fn answer_restore_membership(
        listener: &tokio::net::TcpListener,
        user: &str,
        denied: bool,
    ) {
        let (status, body) = if denied {
            ("403 Forbidden", serde_json::json!({}))
        } else {
            (
                "200 OK",
                serde_json::json!({"channel_id": "room", "user_id": user}),
            )
        };
        answer_restore_request(
            listener,
            &format!("/channels/room/members/{user}"),
            status,
            body,
        )
        .await;
    }

    async fn answer_restore_request(
        listener: &tokio::net::TcpListener,
        path: &str,
        status: &str,
        body: serde_json::Value,
    ) {
        use crate::controller::send_tests::request_with_headers;
        use tokio::io::AsyncWriteExt;

        let (mut socket, _) = listener.accept().await.unwrap();
        let (headers, _) = request_with_headers(&mut socket).await;
        assert!(headers.starts_with(&format!("GET /chat/api/v4{path} ")));
        let body = body.to_string();
        socket.write_all(format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len(),
        ).as_bytes()).await.unwrap();
    }

    fn test_handle(generation: u8) -> local_state::SessionHandle {
        serde_json::from_value(serde_json::json!({
            "account": "1".repeat(64),
            "generation": format!("{generation:064x}")
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn explicit_sign_out_withholds_retained_review_and_copy_on_relogin() {
        use crate::controller::{runtime::fixture_remembered_binding, send_tests::credentials};
        let mut fixture = RetainedDeliveryFixture::new().await;
        let ready = fixture.ready().await;
        let Content::Ready(preview) = ready.review.unwrap().content else {
            panic!("expected a preview ticket")
        };
        fixture
            .profile
            .scope(async {
                assert!(
                    fixture
                        .controller
                        .consume_retained_text(2, 0, TextUse::Copy, preview)
                        .is_none()
                );
            })
            .await;
        let (old_permit, _) = fixture
            .profile
            .scope(async {
                fixture
                    .controller
                    .consume_retained_text(2, 0, TextUse::Preview, preview)
                    .unwrap()
            })
            .await;
        fixture
            .profile
            .scope(async {
                assert!(
                    fixture
                        .controller
                        .consume_retained_text(2, 0, TextUse::Preview, preview)
                        .is_none()
                );
            })
            .await;
        fixture.sign_out_in_other_instance().await;
        fixture
            .profile
            .scope(async {
                let controller = &mut fixture.controller;
                let replacement = test_handle(2);
                let client = controller.client.as_ref().unwrap();
                fixture
                    .profile
                    .remember_after_expiry(replacement.clone(), credentials::verified(client));
                controller.session = Some(fixture_remembered_binding(client, &replacement));
                assert_eq!(controller.retained_draft_panel(), Panel::default());
                assert!(controller.request_retained_copy(2, 0, 5).is_none());
                controller.reconcile_retained_drafts();
                assert!(!old_permit.write_if_current(|| panic!("old review released a copy")));
                assert_eq!(controller.retained_draft_inputs.len(), 1);
            })
            .await;
    }

    #[tokio::test]
    async fn preview_ticket_cannot_be_redeemed_under_another_remembered_generation() {
        use crate::controller::{
            runtime::fixture_remembered_binding, send_tests::credentials, session_binding::Catalog,
        };

        let mut fixture = RetainedDeliveryFixture::new().await;
        let Content::Ready(ticket) = fixture.ready().await.review.unwrap().content else {
            panic!("expected a preview ticket");
        };
        fixture
            .profile
            .scope(async {
                let controller = &mut fixture.controller;
                let client = controller.client.as_ref().unwrap();
                let replacement = test_handle(2);
                assert_eq!(
                    credentials::FakeCatalog.forget(&fixture.original).unwrap(),
                    local_state::SessionRemoval::Removed
                );
                fixture
                    .profile
                    .remember_after_expiry(replacement.clone(), credentials::verified(client));
                controller.session = Some(fixture_remembered_binding(client, &replacement));
                let review = controller.retained_review.active.as_ref().unwrap();
                assert!(
                    controller.reviewed_input(review).is_some(),
                    "expiry alone preserves continuity"
                );
                assert!(
                    controller
                        .consume_retained_text(2, 0, TextUse::Preview, ticket)
                        .is_none()
                );
            })
            .await;
    }

    #[tokio::test]
    async fn revoked_review_rejects_queued_and_already_authorized_copy_before_render() {
        let mut controller = Controller::default();
        let permit = CopyPermit::default();
        controller.retained_review.active = Some(Review {
            ticket: 5,
            remembered_handle: None,
            intent: controller.intent,
            membership: controller.membership_revision,
            thread_posts: None,
            unavailable_posts: None,
            selection: Selection::default(),
            target: ReviewTarget::Editor(RetainedAddress {
                origin: 1,
                destination: Destination {
                    room: "room".into(),
                    root: None,
                },
            }),
            result: Some(true),
            job: tokio::spawn(std::future::pending::<()>()).abort_handle(),
            copy_permit: permit.clone(),
            preview_ticket: TextTicket::issue(),
            preview_consumed: false,
            copy_ticket: None,
        });
        // A copy result can already be in the UI queue when the next controller
        // update invalidates the review. Do not deliver a replacement snapshot.
        assert!(permit.write_if_current(|| true));
        controller.reconcile_retained_drafts();
        assert!(!permit.write_if_current(|| panic!("a revoked copy reached the clipboard")));

        let (send, mut receive) = tokio::sync::oneshot::channel();
        controller.retained_draft_action(
            controller.epoch,
            controller.intent,
            Action::RequestCopy(5, send),
        );
        assert!(matches!(receive.try_recv(), Ok(None)));
    }
}
