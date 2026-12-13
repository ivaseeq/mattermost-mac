use crate::{Error, LocalState, Result, drafts::valid_draft_file_ids};
use serde::{Deserialize, Serialize};
use std::{fmt, fs};

/// The exact payload of an attempted POST. The pending ID must also be sent to
/// Mattermost so that a later history read can find the same submission.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingSend {
    pub pending_id: String,
    pub channel_id: String,
    pub root_id: Option<String>,
    pub body: String,
    pub file_ids: Vec<String>,
}

impl PendingSend {
    pub(crate) fn valid(&self) -> bool {
        fn identifier(value: &str) -> bool {
            !value.is_empty()
                && !value
                    .chars()
                    .any(|ch| ch.is_whitespace() || ch.is_control())
        }

        identifier(&self.pending_id)
            && self.pending_id.len() <= 120
            && identifier(&self.channel_id)
            && self.root_id.as_deref().is_none_or(identifier)
            && self.file_ids.iter().all(|id| identifier(id))
            && (!self.body.trim().is_empty() || !self.file_ids.is_empty())
    }
}

impl fmt::Debug for PendingSend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingSend").finish_non_exhaustive()
    }
}

/// Evidence from a successful POST or read-only reconciliation. Supply the
/// authenticated server and the author, destination, and marker from the post.
pub struct ConfirmedSend<'a> {
    pub server: &'a str,
    pub user_id: &'a str,
    pub channel_id: &'a str,
    pub root_id: Option<&'a str>,
    pub pending_id: &'a str,
}

pub struct CompletedSend {
    pub draft_cleared: bool,
    pub file_ids: Vec<String>,
}

impl fmt::Debug for CompletedSend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompletedSend")
            .field("draft_cleared", &self.draft_cleared)
            .finish_non_exhaustive()
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct RecordedSend {
    pub(crate) send: PendingSend,
    #[serde(default)]
    draft_files_bound: bool,
    // Sticky until the attempt is removed. Changing the draft back to the
    // submitted text after an edit still makes it a newer draft.
    pub(crate) preserve_draft: bool,
}

impl LocalState {
    /// Durably reserve this destination before the only POST for this attempt.
    /// An existing attempt always requires reconciliation or explicit discard.
    pub fn record_send(&mut self, send: &PendingSend) -> Result<()> {
        self.reserve_send(send, false)
    }

    /// Bind a new editor send to the current durable attachment selection.
    pub fn record_draft_send(&mut self, send: &PendingSend) -> Result<()> {
        self.reserve_send(send, true)
    }

    fn reserve_send(&mut self, send: &PendingSend, check_draft_files: bool) -> Result<()> {
        if !send.valid() {
            return Err(Error::InvalidPendingSend);
        }
        let path = self.path(&send.channel_id, send.root_id.as_deref())?;
        let _lock = self.lock_active()?;
        let mut state = self.read_destination(&path)?;
        if state.pending.is_some() {
            return Err(Error::PendingSendExists);
        }
        if check_draft_files && self.read_draft_file_ids(&path)? != send.file_ids {
            return Err(Error::InvalidLocalRecord);
        }
        state.pending = Some(RecordedSend {
            send: send.clone(),
            draft_files_bound: check_draft_files,
            preserve_draft: state.draft != send.body,
        });
        self.write_destination(&path, &state)?;
        self.index_draft_after_write(&send.channel_id, send.root_id.as_deref(), &path);
        Ok(())
    }

    pub fn pending_send(
        &self,
        channel_id: &str,
        root_id: Option<&str>,
    ) -> Result<Option<PendingSend>> {
        let path = self.path(channel_id, root_id)?;
        let _lock = self.lock_active()?;
        Ok(self
            .read_destination(&path)?
            .pending
            .map(|attempt| attempt.send))
    }

    /// Find saved attempts for this account after startup. Reconcile them by
    /// reading server state. This list gives no permission to dispatch a POST.
    pub fn pending_sends(&self) -> Result<Vec<PendingSend>> {
        self.scan_pending_sends(false).map(|(attempts, _)| attempts)
    }

    /// Load attempts for read-only reconciliation and report whether any
    /// invalid destination records were skipped. Skipped records stay on disk.
    /// Account and I/O failures still abort the scan.
    pub fn pending_sends_for_recovery(&self) -> Result<(Vec<PendingSend>, bool)> {
        self.scan_pending_sends(true)
    }

    fn scan_pending_sends(&self, skip_invalid_records: bool) -> Result<(Vec<PendingSend>, bool)> {
        let _lock = self.lock_active()?;
        let mut attempts = Vec::new();
        let mut skipped_invalid_records = false;
        for entry in fs::read_dir(&self.directory)? {
            let entry = entry?;
            let name = entry.file_name();
            // Storage keys are lowercase hex. Ignore the account lock and
            // temporary files left behind by an interrupted write.
            if !name.to_str().is_some_and(|name| {
                name.len() == 64
                    && name
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            }) {
                continue;
            }
            let state = match self.read_destination(&entry.path()) {
                Ok(state) => state,
                Err(Error::InvalidLocalRecord) if skip_invalid_records => {
                    skipped_invalid_records = true;
                    continue;
                }
                Err(error) => return Err(error),
            };
            if let Some(attempt) = state.pending {
                attempts.push(attempt.send);
            }
        }
        Ok((attempts, skipped_invalid_records))
    }

    /// Complete one attempt only when the authenticated server, post author,
    /// destination, and pending ID match. Draft cleanup and acknowledgement
    /// are committed in the same atomic file replacement.
    pub fn confirm_send(&mut self, proof: ConfirmedSend<'_>) -> Result<Option<CompletedSend>> {
        if !self.matches_account(proof.server, proof.user_id) {
            return Ok(None);
        }
        let path = self.path(proof.channel_id, proof.root_id)?;
        let _lock = self.lock_active()?;
        let mut state = self.read_destination(&path)?;
        let Some(attempt) = state
            .pending
            .take()
            .filter(|attempt| attempt.send.pending_id == proof.pending_id)
        else {
            return Ok(None);
        };
        let draft_cleared =
            !state.draft.is_empty() && !attempt.preserve_draft && state.draft == attempt.send.body;
        if draft_cleared {
            state.draft.clear();
        }
        if !attempt.send.file_ids.is_empty() {
            let mut ids = self.read_draft_file_ids(&path)?;
            let previous_count = ids.len();
            ids.retain(|id| !attempt.send.file_ids.contains(id));
            if ids.len() != previous_count {
                // If interrupted here, the pending record still supports GET
                // reconciliation. It can never authorize another POST.
                self.write_draft_file_ids(&path, &ids)?;
            }
        }
        self.write_destination(&path, &state)?;
        Ok(Some(CompletedSend {
            draft_cleared,
            file_ids: attempt.send.file_ids,
        }))
    }

    /// Forget an attempt only after a definitive rejection or explicit user
    /// confirmation. Leave the editable draft available for a new send.
    pub fn discard_send(
        &mut self,
        channel_id: &str,
        root_id: Option<&str>,
        pending_id: &str,
    ) -> Result<bool> {
        let path = self.path(channel_id, root_id)?;
        let _lock = self.lock_active()?;
        let mut state = self.read_destination(&path)?;
        let Some(attempt) = state
            .pending
            .take()
            .filter(|attempt| attempt.send.pending_id == pending_id)
        else {
            return Ok(false);
        };
        if !attempt.draft_files_bound
            && !attempt.send.file_ids.is_empty()
            && valid_draft_file_ids(&attempt.send.file_ids)
            && self.read_draft_file_ids(&path)?.is_empty()
        {
            // Older clients only stored these IDs in the outbox. After
            // discard they must still pass the draft verification path.
            self.write_draft_file_ids(&path, &attempt.send.file_ids)?;
        }
        self.write_destination(&path, &state)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{path::Path, process::Command, sync::Barrier, thread};

    const SERVER: &str = "https://fixture.example/postroom";
    const AUTHOR: &str = "fixture-user-one";

    fn fixture_send(pending_id: &str, root_id: Option<&str>) -> PendingSend {
        PendingSend {
            pending_id: pending_id.to_owned(),
            channel_id: "fixture-channel".to_owned(),
            root_id: root_id.map(str::to_owned),
            body: "Message with a fixture attachment".to_owned(),
            file_ids: vec!["fixture-file-1".to_owned(), "fixture-file-2".to_owned()],
        }
    }

    fn proof(send: &PendingSend) -> ConfirmedSend<'_> {
        ConfirmedSend {
            server: SERVER,
            user_id: AUTHOR,
            channel_id: &send.channel_id,
            root_id: send.root_id.as_deref(),
            pending_id: &send.pending_id,
        }
    }

    fn open(base: &Path) -> LocalState {
        LocalState::open_at(base, SERVER, AUTHOR).unwrap()
    }

    #[test]
    fn record_attempt_in_restart_fixture_child() {
        let Some(base) = std::env::var_os("POSTROOM_OUTBOX_RESTART_FIXTURE") else {
            return;
        };
        let mut state = open(Path::new(&base));
        let send = fixture_send("fixture-submit-one", Some("fixture-thread"));
        let destination = state
            .path(&send.channel_id, send.root_id.as_deref())
            .unwrap();
        // Simulate a previously shipped version's plain-text draft format.
        fs::write(destination, &send.body).unwrap();
        state.record_send(&send).unwrap();
        // The process exits after the simulated POST without handling its receipt.
    }

    #[test]
    fn restart_blocks_duplicate_post_until_matching_receipt_and_cleans_confirmed_state() {
        let base = tempfile::tempdir().unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "outbox::tests::record_attempt_in_restart_fixture_child",
            ])
            .env("POSTROOM_OUTBOX_RESTART_FIXTURE", base.path())
            .output()
            .unwrap();
        assert!(child.status.success(), "the isolated sender process failed");

        let mut state = open(base.path());
        let send = fixture_send("fixture-submit-one", Some("fixture-thread"));
        let root = send.root_id.as_deref();
        assert_eq!(
            state.pending_sends().unwrap().as_slice(),
            std::slice::from_ref(&send)
        );
        assert_eq!(
            state.pending_send(&send.channel_id, root).unwrap(),
            Some(send.clone())
        );
        assert_eq!(state.draft(&send.channel_id, root), send.body);
        assert!(
            state
                .pending_send(&send.channel_id, None)
                .unwrap()
                .is_none()
        );

        let follow_up = fixture_send("fixture-submit-two", root);
        for attempted in [&send, &follow_up] {
            assert!(matches!(
                state.record_send(attempted),
                Err(Error::PendingSendExists)
            ));
        }

        let wrong_author = ConfirmedSend {
            user_id: "fixture-user-two",
            ..proof(&send)
        };
        let wrong_server = ConfirmedSend {
            server: "https://fixture.example/other",
            ..proof(&send)
        };
        let wrong_room = ConfirmedSend {
            channel_id: "fixture-other",
            ..proof(&send)
        };
        let wrong_thread = ConfirmedSend {
            root_id: None,
            ..proof(&send)
        };
        let wrong_pending = ConfirmedSend {
            pending_id: "unrelated-attempt",
            ..proof(&send)
        };
        for wrong in [
            wrong_author,
            wrong_server,
            wrong_room,
            wrong_thread,
            wrong_pending,
        ] {
            assert!(state.confirm_send(wrong).unwrap().is_none());
        }
        assert_eq!(
            state.pending_sends().unwrap().as_slice(),
            std::slice::from_ref(&send)
        );

        let completed = state.confirm_send(proof(&send)).unwrap().unwrap();
        assert!(completed.draft_cleared);
        assert_eq!(completed.file_ids, send.file_ids);
        let restarted_again = open(base.path());
        assert!(restarted_again.pending_sends().unwrap().is_empty());
        assert!(restarted_again.draft(&send.channel_id, root).is_empty());
        assert!(
            !restarted_again
                .path(&send.channel_id, root)
                .unwrap()
                .exists()
        );

        state.record_send(&follow_up).unwrap();
        assert!(state.confirm_send(proof(&send)).unwrap().is_none());
        assert!(
            !state
                .discard_send(&send.channel_id, root, &send.pending_id)
                .unwrap()
        );
        assert_eq!(state.pending_sends().unwrap(), [follow_up]);
    }

    #[test]
    fn confirmation_preserves_edits_even_if_the_new_draft_returns_to_the_submitted_text() {
        let base = tempfile::tempdir().unwrap();
        let mut state = open(base.path());
        let send = fixture_send("original", None);
        state.set_draft(&send.channel_id, None, &send.body).unwrap();
        state.record_send(&send).unwrap();
        state
            .set_draft(&send.channel_id, None, "A newly edited draft")
            .unwrap();

        let mut reopened = open(base.path());
        reopened
            .set_draft(&send.channel_id, None, &send.body)
            .unwrap();
        let result = reopened.confirm_send(proof(&send)).unwrap().unwrap();
        assert!(!result.draft_cleared);
        assert_eq!(result.file_ids, send.file_ids);
        let after = open(base.path());
        assert_eq!(after.draft(&send.channel_id, None), send.body);
        assert!(after.pending_sends().unwrap().is_empty());
    }

    #[test]
    fn discard_leaves_the_new_draft_and_other_destinations() {
        let base = tempfile::tempdir().unwrap();
        let mut state = open(base.path());
        let first = fixture_send("first", None);
        let reply = fixture_send("reply", Some("thread"));
        state
            .set_draft(&first.channel_id, None, &first.body)
            .unwrap();
        state.record_send(&first).unwrap();
        state.record_send(&reply).unwrap();
        state
            .set_draft(&first.channel_id, None, "New draft")
            .unwrap();
        assert!(
            state
                .discard_send(&first.channel_id, None, &first.pending_id)
                .unwrap()
        );
        let reopened = open(base.path());
        assert_eq!(reopened.draft(&first.channel_id, None), "New draft");
        assert_eq!(reopened.pending_sends().unwrap(), [reply]);
    }

    #[test]
    fn concurrent_handles_grant_only_one_destination_reservation() {
        let base = tempfile::tempdir().unwrap();
        let first = fixture_send("parallel-1", None);
        let second = fixture_send("parallel-2", None);
        let barrier = Barrier::new(2);
        let mut left = open(base.path());
        let mut right = open(base.path());
        let (one, two) = thread::scope(|scope| {
            let other = scope.spawn(|| {
                barrier.wait();
                right.record_send(&second)
            });
            barrier.wait();
            (left.record_send(&first), other.join().unwrap())
        });
        assert!(matches!(
            (one, two),
            (Ok(()), Err(Error::PendingSendExists)) | (Err(Error::PendingSendExists), Ok(()))
        ));
        assert_eq!(open(base.path()).pending_sends().unwrap().len(), 1);
    }

    #[test]
    fn explicit_erasure_leaves_the_second_account_and_installation_and_fences_old_handles() {
        let base = tempfile::tempdir().unwrap();
        let mut selected = open(base.path());
        let mut stale = open(base.path());
        let another_account = "fixture-user-two";
        let another_server = "https://fixture.example/other-installation";
        let mut peer = LocalState::open_at(base.path(), SERVER, another_account).unwrap();
        let mut other = LocalState::open_at(base.path(), another_server, AUTHOR).unwrap();
        let send = fixture_send("shared-fixture-marker", None);

        for (state, text) in [
            (&mut selected, "First account"),
            (&mut peer, "Second account"),
            (&mut other, "Different installation"),
        ] {
            state.set_draft(&send.channel_id, None, text).unwrap();
            state.record_send(&send).unwrap();
        }
        // Reopening after an expiry leaves local state alone.
        let resumed = open(base.path());
        assert_eq!(resumed.draft(&send.channel_id, None), "First account");
        assert_eq!(
            resumed.pending_sends().unwrap().as_slice(),
            std::slice::from_ref(&send)
        );

        selected.erase_account().unwrap();
        selected.erase_account().unwrap();
        assert!(!selected.directory.exists());
        assert_eq!(peer.draft(&send.channel_id, None), "Second account");
        assert_eq!(
            other.draft(&send.channel_id, None),
            "Different installation"
        );
        assert_eq!(
            peer.pending_sends().unwrap().as_slice(),
            std::slice::from_ref(&send)
        );
        assert_eq!(
            other.pending_sends().unwrap().as_slice(),
            std::slice::from_ref(&send)
        );

        let mut fresh = open(base.path());
        assert!(fresh.draft(&send.channel_id, None).is_empty());
        assert!(fresh.pending_sends().unwrap().is_empty());
        fresh
            .set_draft(&send.channel_id, None, "After sign-in")
            .unwrap();
        assert!(matches!(
            stale.set_draft(&send.channel_id, None, &send.body),
            Err(Error::AccountErased)
        ));
        assert!(matches!(
            stale.record_send(&send),
            Err(Error::AccountErased)
        ));
        assert!(matches!(stale.pending_sends(), Err(Error::AccountErased)));
        assert!(matches!(
            stale.confirm_send(proof(&send)),
            Err(Error::AccountErased)
        ));
        assert!(matches!(stale.erase_account(), Err(Error::AccountErased)));
        assert_eq!(fresh.draft(&send.channel_id, None), "After sign-in");
    }

    #[test]
    fn corrupt_state_blocks_post_and_never_leaks_record_contents_in_diagnostics() {
        let base = tempfile::tempdir().unwrap();
        let mut state = open(base.path());
        let send = fixture_send("private-attempt-id", Some("private-root-id"));
        let path = state
            .path(&send.channel_id, send.root_id.as_deref())
            .unwrap();
        fs::write(
            path,
            b"\xffPostroom-outbox-v1\n{\"malformed\":\"private-record-text\"",
        )
        .unwrap();
        let error = state.record_send(&send).unwrap_err();
        assert!(matches!(error, Error::InvalidLocalRecord));
        let diagnostics = format!("{error:?}: {error}; {send:?}");
        for private in [
            "private-record-text",
            "private-attempt-id",
            "private-root-id",
            &send.body,
            &send.file_ids[0],
        ] {
            assert!(!diagnostics.contains(private));
        }
    }
}
