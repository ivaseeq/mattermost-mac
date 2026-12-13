mod selection;
#[cfg(test)]
mod tests;

use super::*;
use crate::media::AttachmentSelection;
use std::collections::VecDeque;

const RECENT_NOTICES: usize = 8;

pub(crate) struct AttachmentScope {
    epoch: u64,
    server: String,
    intent: u64,
    selection: Selection,
    membership: u64,
    key: Destination,
}

impl AttachmentScope {
    pub(crate) fn capture(view: &Snapshot, intent: u64, reply: bool) -> Option<Self> {
        if !view.signed_in || view.intent != intent {
            return None;
        }
        Some(Self {
            epoch: view.epoch,
            server: view.server.clone(),
            intent,
            selection: view.selection.clone(),
            membership: view.membership_revision,
            key: view.selection.destination(reply)?,
        })
    }

    pub(crate) fn matches(&self, view: &Snapshot, intent: u64) -> bool {
        view.signed_in
            && self.epoch == view.epoch
            && self.server == view.server
            && self.intent == intent
            && self.intent == view.intent
            && self.selection == view.selection
            && self.membership == view.membership_revision
    }
}

struct Batch {
    id: u64,
    team: String,
    key: Destination,
    total: usize,
    current: String,
    remaining: VecDeque<UploadItem>,
    job: Option<AbortHandle>,
    problems: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct UploadStatus {
    pub batch: u64,
    pub name: String,
    pub position: usize,
    pub total: usize,
}

enum UploadItem {
    File { path: PathBuf, pasted: bool },
    Image { name: &'static str, bytes: Vec<u8> },
}

impl UploadItem {
    fn name(&self) -> String {
        match self {
            Self::File { path, .. } => path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            Self::Image { name, .. } => (*name).into(),
        }
    }

    async fn upload(self, client: &Client, room: &str) -> std::result::Result<FileInfo, FileError> {
        match self {
            Self::File {
                path,
                pasted: false,
            } => client.upload_file(room, &path).await,
            Self::File { path, pasted: true } => client.upload_pasted_file(room, &path).await,
            Self::Image { name, bytes } => client.upload_pasted_image(room, name, bytes).await,
        }
    }
}

#[derive(Default)]
pub(super) struct Uploads {
    serial: u64,
    pub(super) last_cancelled: Option<u64>,
    batch: Option<Batch>,
    notices: VecDeque<(Destination, String)>,
}

impl Uploads {
    pub(super) fn contains(&self, key: &Destination) -> bool {
        self.batch.as_ref().is_some_and(|batch| &batch.key == key)
    }

    pub(super) fn notice(&self, key: &Destination) -> Option<&str> {
        self.notices
            .iter()
            .find(|(destination, _)| destination == key)
            .map(|(_, message)| message.as_str())
    }

    pub(super) fn status(&self, key: &Destination) -> Option<UploadStatus> {
        let batch = self.batch.as_ref().filter(|batch| &batch.key == key)?;
        batch.job.as_ref()?;
        Some(UploadStatus {
            batch: batch.id,
            name: batch.current.clone(),
            position: batch.total - batch.remaining.len(),
            total: batch.total,
        })
    }

    fn set_notice(&mut self, key: Destination, message: String) {
        self.notices.retain(|(destination, _)| destination != &key);
        if !message.is_empty() {
            if self.notices.len() == RECENT_NOTICES {
                self.notices.pop_front();
            }
            self.notices.push_back((key, message));
        }
    }

    fn stop(&mut self, reason: Option<&str>) {
        let Some(mut batch) = self.batch.take() else {
            return;
        };
        if let Some(job) = batch.job.take() {
            job.abort();
        }
        if let Some(reason) = reason {
            batch.problems.push(reason.to_owned());
            let skipped = batch.remaining.len();
            if skipped != 0 {
                batch.problems.push(format!(
                    "Skipped {skipped} remaining attachment{}.",
                    if skipped == 1 { "" } else { "s" }
                ));
            }
        }
        self.set_notice(batch.key, batch.problems.join("\n"));
    }
}

impl Controller {
    fn attachment_scope_current(&self, scope: &AttachmentScope) -> bool {
        self.current(scope.epoch)
            && self
                .client
                .as_ref()
                .is_some_and(|client| client.server() == scope.server)
            && self.intent == scope.intent
            && self.workspace.selection == scope.selection
            && self.membership_revision == scope.membership
            && self.can_use_draft_attachments(&scope.key)
    }

    pub(super) fn cancel_upload(&mut self, scope: AttachmentScope, id: u64) {
        // Stopping an exact batch grants no access and starts no transfer.
        // A different room's membership event or a navigation after the
        // click must not cause the remaining files to be uploaded.
        if self.current(scope.epoch)
            && self
                .client
                .as_ref()
                .is_some_and(|client| client.server() == scope.server)
            && self.uploads.batch.as_ref().is_some_and(|batch| {
                batch.id == id && batch.key == scope.key && batch.team == scope.selection.team
            })
        {
            // A requested stop is an acknowledgement, not a retryable
            // transfer error. Preserve any earlier per-file failures.
            self.uploads.stop(None);
            self.uploads.last_cancelled = Some(id);
        }
    }

    pub(super) fn queue_attachments(
        &mut self,
        scope: AttachmentScope,
        selection: AttachmentSelection,
    ) {
        if !self.attachment_scope_current(&scope) {
            return;
        }
        let key = scope.key;
        if self.uploads.batch.is_some()
            || self.attachment_checks.contains(&key)
            || self
                .workspace
                .drafts
                .attempts
                .get(&key)
                .is_some_and(|attempt| attempt.checking)
        {
            self.uploads.set_notice(
                key,
                "Attachments or delivery are busy. Try again when they finish.".into(),
            );
            return;
        }
        if self.storage_failed || !self.load_draft_attachments(&key) {
            self.uploads
                .set_notice(key, "Couldn’t open this draft’s attachment storage.".into());
            return;
        }
        let slots = MAX_POST_FILES.saturating_sub(self.attachment_ids(&key).len());
        let items = match selection {
            AttachmentSelection::Files { paths, pasted } => {
                selection::prepare(paths, slots).map(|(paths, duplicates)| {
                    (
                        paths
                            .into_iter()
                            .map(|path| UploadItem::File { path, pasted })
                            .collect(),
                        duplicates,
                    )
                })
            }
            AttachmentSelection::Image { name, bytes } if slots > 0 => {
                Ok((VecDeque::from([UploadItem::Image { name, bytes }]), 0))
            }
            AttachmentSelection::Image { .. } => Err(()),
        };
        let Ok((remaining, duplicates)) = items else {
            self.uploads.set_notice(key, format!(
                "A message can contain at most {MAX_POST_FILES} attachments. Choose at most {slots} more."
            ));
            return;
        };
        if remaining.is_empty() {
            return;
        }
        self.uploads.set_notice(key.clone(), String::new());
        self.uploads.serial = self.uploads.serial.wrapping_add(1);
        self.uploads.batch = Some(Batch {
            id: self.uploads.serial,
            team: scope.selection.team,
            key,
            total: remaining.len(),
            current: String::new(),
            remaining,
            job: None,
            problems: if duplicates == 0 {
                Vec::new()
            } else {
                vec![format!(
                    "Skipped {duplicates} duplicate selection{}.",
                    if duplicates == 1 { "" } else { "s" }
                )]
            },
        });
        self.upload_next();
    }

    pub(super) fn cancel_inaccessible_upload(&mut self) {
        if self
            .upload_room()
            .is_some_and(|room| self.denied.contains_key(room))
        {
            self.stop_room_upload();
        }
    }

    pub(super) fn upload_room(&self) -> Option<&str> {
        self.uploads
            .batch
            .as_ref()
            .map(|batch| batch.key.room.as_str())
    }

    pub(super) fn cancel_upload_in_missing_team(&mut self) {
        if self.uploads.batch.as_ref().is_some_and(|batch| {
            !self
                .workspace
                .teams
                .iter()
                .any(|team| team.id == batch.team)
        }) {
            self.stop_room_upload();
        }
    }

    pub(super) fn cancel_upload_not_in_directory(&mut self, team: &str, rooms: &[Room]) {
        if self.uploads.batch.as_ref().is_some_and(|batch| {
            batch.team == team && !rooms.iter().any(|room| room.id == batch.key.room)
        }) {
            self.stop_room_upload();
        }
    }

    pub(super) fn stop_room_upload(&mut self) {
        self.uploads.stop(Some(
            "Upload stopped because this conversation is no longer available.",
        ));
    }

    pub(super) fn stop_upload_when_access_changes(&mut self) {
        self.uploads.stop(Some(
            "Upload stopped while conversation access was being rechecked. Choose the remaining files again.",
        ));
    }

    pub(super) fn cancel_thread_upload(&mut self, room: &str, root: &str) {
        if self
            .uploads
            .batch
            .as_ref()
            .is_some_and(|batch| batch.key.room == room && batch.key.root.as_deref() == Some(root))
        {
            self.uploads.stop(Some(
                "Upload stopped because this thread is no longer available.",
            ));
        }
    }

    pub(super) fn cancel_deleted_thread_upload(
        &mut self,
        change: &crate::post_actions::ConfirmedChange,
    ) {
        if self.uploads.batch.as_ref().is_some_and(|batch| {
            batch.key.room == change.room
                && batch
                    .key
                    .root
                    .as_deref()
                    .is_some_and(|root| change.removes(root))
        }) {
            self.uploads
                .stop(Some("Upload stopped because this thread was deleted."));
        }
    }

    fn upload_next(&mut self) {
        self.cancel_inaccessible_upload();
        let Some(batch) = self.uploads.batch.as_mut() else {
            return;
        };
        let Some(item) = batch.remaining.pop_front() else {
            self.uploads.stop(None);
            return;
        };
        let Some(client) = self.client.clone() else {
            self.uploads
                .stop(Some("Upload stopped because the session ended."));
            return;
        };
        let (epoch, id, key) = (self.epoch, batch.id, batch.key.clone());
        let name = item.name();
        batch.current.clone_from(&name);
        batch.job = Some(self.jobs.spawn(async move {
            let result = async {
                if let Some(root) = &key.root {
                    let posts = client.thread(root).await?;
                    if !posts.iter().any(|post| {
                        post.id == *root && post.channel_id == key.room && post.root_id.is_empty()
                    }) {
                        return Err(
                            Error::InvalidInput("This thread is no longer available.").into()
                        );
                    }
                }
                // A directory for another team cannot establish access to
                // this batch's original room. Check each file separately.
                // Revocation can still race the separate upload request.
                client.require_draft_file_membership(&key.room).await?;
                item.upload(&client, &key.room).await
            }
            .await;
            Job::Upload(epoch, id, name, result)
        }));
    }

    pub(super) fn complete_upload(
        &mut self,
        id: u64,
        name: String,
        result: std::result::Result<FileInfo, FileError>,
    ) {
        self.cancel_inaccessible_upload();
        let Some(batch) = self.uploads.batch.as_mut().filter(|batch| batch.id == id) else {
            return;
        };
        batch.job = None;
        let key = batch.key.clone();
        match result {
            Ok(file) => {
                if self.attachment_ids(&key).contains(&file.id) {
                    if let Some(batch) = self.uploads.batch.as_mut() {
                        batch.problems.push(format!(
                            "{name}: the server returned an attachment already in the draft."
                        ));
                    }
                } else {
                    self.save_uploaded_attachment(&key, file);
                    if self.storage_failed {
                        self.uploads.stop(Some(
                            "Upload stopped because an attachment couldn’t be saved in the draft.",
                        ));
                        return;
                    }
                }
            }
            Err(error) if error.is_unauthorized() => {
                self.expired();
                return;
            }
            Err(error @ FileError::Api(api))
                if matches!(status(api), Some(403 | 404))
                    || matches!(api, Error::InvalidInput(_)) =>
            {
                batch.problems.push(format!("{name}: {error}"));
                self.uploads.stop(Some(
                    "Upload stopped because the destination is no longer available.",
                ));
                return;
            }
            Err(error) => batch.problems.push(format!("{name}: {error}")),
        }
        self.upload_next();
    }
}
