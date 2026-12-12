use super::*;

const SAVED_ATTACHMENT: &str = "Saved attachment";
const UNAVAILABLE_ATTACHMENT: &str = "Unavailable attachment";

#[derive(Clone, Eq, PartialEq)]
struct AttachmentVisit {
    selection: Selection,
    intent: u64,
    membership: u64,
}

pub(super) struct CheckedAttachments {
    visit: AttachmentVisit,
    error: Option<&'static str>,
}

pub(super) struct AttachmentCheck {
    pub(super) epoch: u64,
    visit: AttachmentVisit,
    key: Destination,
    ids: Vec<String>,
    send: Option<Draft>,
    thread_state: Option<(u64, u64)>,
}

fn placeholder(id: String, name: &str) -> FileInfo {
    FileInfo {
        id,
        name: name.into(),
        size: None,
        mime_type: None,
    }
}

impl Controller {
    pub(super) fn can_use_draft_attachments(&self, key: &Destination) -> bool {
        navigation_is_current(&self.navigation, self.intent)
            && self
                .workspace
                .selection
                .destination(key.root.is_some())
                .as_ref()
                == Some(key)
            && self.workspace.known_rooms.contains(&key.room)
            && !self.denied.contains_key(&key.room)
    }

    fn attachment_visit(&self) -> AttachmentVisit {
        AttachmentVisit {
            selection: self.workspace.selection.clone(),
            intent: self.intent,
            membership: self.membership_revision,
        }
    }

    pub(super) fn attachment_ids(&self, key: &Destination) -> Vec<String> {
        self.attachments
            .get(key)
            .into_iter()
            .flatten()
            .map(|file| file.id.clone())
            .collect()
    }

    pub(super) fn load_draft_attachments(&mut self, key: &Destination) -> bool {
        if self.attachments.contains_key(key) {
            return true;
        }
        if !self.can_use_draft_attachments(key) {
            return false;
        }
        let Some(store) = &self.store else {
            return false;
        };
        let Ok(ids) = store.draft_file_ids(&key.room, key.root.as_deref()) else {
            self.storage_error = "Couldn’t read this draft’s attachments from disk.".into();
            return false;
        };
        if !ids.is_empty() {
            self.restored_files.insert(key.clone(), None);
        }
        self.attachments.insert(
            key.clone(),
            ids.into_iter()
                .map(|id| placeholder(id, SAVED_ATTACHMENT))
                .collect(),
        );
        true
    }

    fn save_attachment_ids(&mut self, key: &Destination, ids: &[String]) -> bool {
        let previous = self.attachment_ids(key);
        self.store.as_mut().is_some_and(|store| {
            store
                .set_draft_file_ids(&key.room, key.root.as_deref(), &previous, ids)
                .is_ok()
        })
    }

    pub(super) fn save_uploaded_attachment(&mut self, key: &Destination, file: FileInfo) {
        let mut ids = self.attachment_ids(key);
        if ids.contains(&file.id) {
            return;
        }
        ids.push(file.id.clone());
        if self.save_attachment_ids(key, &ids) {
            self.attachments.entry(key.clone()).or_default().push(file);
        } else {
            self.storage_error = "Couldn’t save the uploaded attachment. Sending is paused until you reopen this session.".into();
            self.storage_failed = true;
        }
    }

    pub(super) fn remove_attachment(&mut self, key: &Destination, id: &str) {
        if !self.can_use_draft_attachments(key) {
            return;
        }
        let mut ids = self.attachment_ids(key);
        let Some(index) = ids.iter().position(|current| current == id) else {
            return;
        };
        ids.remove(index);
        if self.save_attachment_ids(key, &ids) {
            if let Some(files) = self.attachments.get_mut(key) {
                files.retain(|file| file.id != id);
            }
            if let Some(checked) = self.restored_files.get_mut(key) {
                *checked = None;
            }
        } else {
            self.storage_error = "Couldn’t remove this attachment from the saved draft.".into();
        }
    }

    pub(super) fn visible_draft_files(&self, key: &Destination) -> Vec<FileInfo> {
        if !self.can_use_draft_attachments(key) {
            return Vec::new();
        }
        let needs_check =
            self.restored_files.contains_key(key) && self.current_attachment_check(key).is_none();
        self.attachments
            .get(key)
            .into_iter()
            .flatten()
            .map(|file| {
                if needs_check {
                    placeholder(file.id.clone(), SAVED_ATTACHMENT)
                } else {
                    file.clone()
                }
            })
            .collect()
    }

    fn current_attachment_check(&self, key: &Destination) -> Option<&CheckedAttachments> {
        self.restored_files
            .get(key)?
            .as_ref()
            .filter(|checked| checked.visit == self.attachment_visit())
    }

    pub(super) fn draft_attachment_error(&self, key: &Destination) -> Option<&'static str> {
        self.current_attachment_check(key)?.error
    }

    pub(super) fn restore_visible_attachments(&mut self) {
        for reply in [false, true] {
            if let Some(key) = self.workspace.selection.destination(reply)
                && self.load_draft_attachments(&key)
                && self.restored_files.contains_key(&key)
                && self.current_attachment_check(&key).is_none()
                && !self.workspace.drafts.attempts.contains_key(&key)
            {
                self.check_draft_attachments(key, None);
            }
        }
    }

    pub(super) fn check_draft_attachments(&mut self, key: Destination, send: Option<Draft>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let ids = self.attachment_ids(&key);
        if ids.is_empty() || !self.can_use_draft_attachments(&key) || self.uploads.contains(&key) {
            return;
        }
        // One channel editor and one thread editor can be verified at a time.
        // Stale jobs occupy a slot until they finish.
        if self.attachment_checks.len() >= 2 {
            if send.is_some() {
                self.error = "Attachment checks are busy. Try sending again.".into();
            }
            return;
        }
        if !self.attachment_checks.insert(key.clone()) {
            return;
        }
        let check = AttachmentCheck {
            epoch: self.epoch,
            visit: self.attachment_visit(),
            thread_state: self.attachment_thread_state(&key),
            key,
            ids,
            send,
        };
        self.jobs.spawn(async move {
            let files = client
                .verify_draft_files(&check.key.room, check.key.root.as_deref(), &check.ids)
                .await;
            Job::DraftFiles(check, files)
        });
    }

    pub(super) fn complete_attachment_check(
        &mut self,
        check: AttachmentCheck,
        result: Result<Vec<Option<FileInfo>>>,
    ) {
        let AttachmentCheck {
            visit,
            key,
            ids,
            send,
            thread_state,
            ..
        } = check;
        self.attachment_checks.remove(&key);
        if !self.can_use_draft_attachments(&key)
            || self.attachment_visit() != visit
            || self.attachment_ids(&key) != ids
            || self.attachment_thread_state(&key) != thread_state
        {
            return;
        }

        let (files, error) = match result {
            Ok(files) => {
                let unavailable = files.iter().any(Option::is_none);
                let files = ids
                    .iter()
                    .cloned()
                    .zip(files)
                    .map(|(id, file)| {
                        file.unwrap_or_else(|| placeholder(id, UNAVAILABLE_ATTACHMENT))
                    })
                    .collect();
                let error = unavailable.then_some(
                    "A saved attachment is unavailable. Remove it or try sending again to recheck.",
                );
                (files, error)
            }
            Err(error) if error.is_unauthorized() => {
                self.expired();
                return;
            }
            Err(error) => {
                let files = ids
                    .iter()
                    .cloned()
                    .map(|id| placeholder(id, SAVED_ATTACHMENT))
                    .collect();
                let message = if matches!(status(error), Some(403 | 404)) {
                    "Couldn’t open the saved attachment’s conversation or thread. Check access and try again."
                } else {
                    "Couldn’t verify saved attachments. Try sending again to recheck."
                };
                (files, Some(message))
            }
        };
        self.attachments.insert(key.clone(), files);
        self.restored_files
            .insert(key.clone(), Some(CheckedAttachments { visit, error }));
        if error.is_none()
            && let Some(draft) = send
            && self.workspace.drafts.entries.get(&key) == Some(&draft)
            && !self.workspace.drafts.attempts.contains_key(&key)
        {
            self.dispatch_send(key, draft, ids);
        }
    }

    fn attachment_thread_state(&self, key: &Destination) -> Option<(u64, u64)> {
        key.root
            .as_ref()
            .map(|_| (self.view_revision, self.thread_revision))
    }
}
