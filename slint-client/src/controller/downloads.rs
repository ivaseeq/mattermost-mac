use super::{Controller, Job, navigation_is_current};
use crate::post_actions::ConfirmedChange;
use crate::workspace::{Destination, Selection};
use mm_client::{Error, FileError, Post, PreparedDownload, Room, Team};
use std::{collections::HashMap, path::PathBuf, time::Duration};
use tokio::sync::oneshot;
use tokio::task::AbortHandle;

const DOWNLOAD_PROOF_CHANGED: &str = "The conversation changed while checking the attachment. Choose Save again from the original message.";
const DOWNLOAD_EXIT_CLEANUP_GRACE: Duration = Duration::from_millis(250);

pub(super) struct Completion {
    epoch: u64,
    id: u64,
    progress: Progress,
}

enum Progress {
    Prepared(Result<PreparedDownload, FileError>),
    Checked {
        prepared: PreparedDownload,
        revision: u64,
        proof: Result<(), Error>,
    },
}

#[derive(Clone)]
struct Source {
    room: String,
    team: Option<String>,
    post: String,
    root: String,
    file: String,
}

struct Transfer {
    source: Source,
    post_revision: u64,
    proof_retried: bool,
    intent: u64,
    selection: Selection,
    job: AbortHandle,
}

#[derive(Default)]
pub(super) struct Downloads {
    sequence: u64,
    active: HashMap<u64, Transfer>,
    cleanup: Vec<oneshot::Receiver<()>>,
}

impl Downloads {
    pub(super) fn track_cleanup(&mut self) -> oneshot::Sender<()> {
        self.cleanup
            .retain_mut(|done| matches!(done.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
        let (sender, receiver) = oneshot::channel();
        self.cleanup.push(receiver);
        sender
    }

    fn cancel_where(&mut self, mut matches: impl FnMut(&Transfer) -> bool) {
        self.active.retain(|_, transfer| {
            if matches(transfer) {
                transfer.job.abort();
                return false;
            }
            true
        });
    }

    pub(super) fn cancel_all(&mut self) {
        self.cancel_where(|_| true);
    }

    pub(super) fn revoke_room(&mut self, room: &str) {
        self.cancel_where(|transfer| transfer.source.room == room);
    }

    pub(super) fn cancel_missing_teams(&mut self, teams: &[Team]) {
        self.cancel_where(|transfer| {
            transfer
                .source
                .team
                .as_ref()
                .is_some_and(|team| !teams.iter().any(|entry| &entry.id == team))
        });
    }

    pub(super) fn cancel_missing_rooms(&mut self, team: &str, rooms: &[Room]) {
        self.cancel_where(|transfer| {
            transfer
                .source
                .team
                .as_deref()
                .is_none_or(|origin| origin == team)
                && !rooms.iter().any(|room| room.id == transfer.source.room)
        });
    }

    pub(super) fn post_changed(&mut self, room: Option<&str>) {
        // The feed identifies the room but may not identify the exact post.
        // Invalidate a positive proof without cancelling its neighbors.
        for transfer in self.active.values_mut() {
            if room.is_none_or(|room| room == transfer.source.room) {
                transfer.post_revision = transfer.post_revision.wrapping_add(1);
            }
        }
    }

    pub(super) fn apply_post_change(&mut self, change: &ConfirmedChange) {
        self.cancel_where(|transfer| {
            let source = &transfer.source;
            source.room == change.room
                && (change.removes(&source.post) || change.removes(&source.root))
        });
    }

    pub(super) fn observe_posts(&mut self, room: &str, posts: &[Post]) {
        // An absent row could just be outside the window. Only a row for the
        // exact source can confirm a missing attachment from this response.
        self.cancel_where(|transfer| {
            let source = &transfer.source;
            source.room == room
                && posts.iter().any(|post| {
                    post.channel_id == room
                        && post.id == source.post
                        && !post.files.iter().any(|file| file.id == source.file)
                })
        });
    }
}

impl Controller {
    /// Cancel and drop queued results without dispatching them. The separate
    /// logout task is handled by the caller.
    pub(super) async fn stop_jobs_for_exit(&mut self) {
        self.downloads.cancel_all();
        self.jobs.shutdown().await;
        // Give responsive volumes time to remove staged files. A kernel
        // write, sync or unlink on an unavailable mount may never return.
        let pending = std::mem::take(&mut self.downloads.cleanup);
        let _ = tokio::time::timeout(DOWNLOAD_EXIT_CLEANUP_GRACE, async {
            for done in pending {
                let _ = done.await;
            }
        })
        .await;
    }

    pub(super) fn download(&mut self, key: Destination, file: String, path: PathBuf) {
        let selection = self.workspace.selection.clone();
        if selection.destination(key.root.is_some()).as_ref() != Some(&key)
            || self.denied.contains_key(&key.room)
        {
            return;
        }
        let mut candidates = self
            .workspace
            .posts
            .iter()
            .chain(&self.workspace.replies)
            .chain(&self.root_post)
            .filter(|post| {
                post.channel_id == key.room && post.files.iter().any(|entry| entry.id == file)
            });
        let Some(post) = candidates.next() else {
            return;
        };
        // The save command contains a file ID. Conflicting visible owners
        // give us no way to recover the post that initiated the chooser.
        if post.id.is_empty() || candidates.any(|candidate| candidate.id != post.id) {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        let team = self
            .workspace
            .rooms
            .iter()
            .find(|room| room.id == key.room)
            .map_or_else(
                || Some(selection.team.clone()),
                |room| (!room.direct).then(|| room.team_id.clone()),
            )
            .filter(|team| !team.is_empty());
        let source = Source {
            room: key.room,
            team,
            post: post.id.clone(),
            root: post.root_id.clone(),
            file: file.clone(),
        };
        let epoch = self.epoch;
        self.downloads.sequence = self.downloads.sequence.wrapping_add(1);
        let id = self.downloads.sequence;
        if self.error == DOWNLOAD_PROOF_CHANGED {
            self.error.clear();
        }
        let cleaned = self.downloads.track_cleanup();
        let job = self.jobs.spawn(async move {
            Job::Download(Completion {
                epoch,
                id,
                progress: Progress::Prepared(
                    client
                        .prepare_download_file_tracked(&file, &path, cleaned)
                        .await,
                ),
            })
        });
        self.downloads.active.insert(
            id,
            Transfer {
                source,
                post_revision: 0,
                proof_retried: false,
                intent: self.intent,
                selection,
                job,
            },
        );
    }

    pub(super) fn complete_download(&mut self, completion: Completion) {
        if !self.current(completion.epoch) {
            return;
        }
        let Some(mut transfer) = self.downloads.active.remove(&completion.id) else {
            return;
        };
        if self.denied.contains_key(&transfer.source.room)
            || transfer
                .source
                .team
                .as_ref()
                .is_some_and(|team| !self.workspace.teams.iter().any(|entry| &entry.id == team))
        {
            return;
        }
        let result = match completion.progress {
            Progress::Prepared(Err(error)) => Err(error),
            Progress::Checked {
                proof: Err(error), ..
            } => Err(error.into()),
            Progress::Prepared(Ok(prepared)) => {
                self.check_download(completion.id, transfer, prepared);
                return;
            }
            Progress::Checked {
                prepared,
                revision,
                proof: Ok(()),
            } => {
                if revision != transfer.post_revision {
                    if transfer.proof_retried {
                        // This notice contains no source details and can
                        // follow an explicit Save across rooms of this session.
                        self.error = DOWNLOAD_PROOF_CHANGED.into();
                    } else {
                        transfer.proof_retried = true;
                        self.check_download(completion.id, transfer, prepared);
                    }
                    return;
                }
                // Publish synchronously in the actor so an event already
                // applied to this scope cannot race a detached rename.
                prepared.publish()
            }
        };
        match result {
            Ok(()) => {}
            Err(error) if error.is_unauthorized() => self.expired(),
            Err(error)
                if self.workspace.selection.matches(&transfer.selection)
                    && navigation_is_current(&self.navigation, transfer.intent) =>
            {
                self.error = error.to_string()
            }
            Err(_) => {}
        }
    }

    fn check_download(&mut self, id: u64, mut transfer: Transfer, prepared: PreparedDownload) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let epoch = self.epoch;
        let revision = transfer.post_revision;
        let source = transfer.source.clone();
        transfer.job = self.jobs.spawn(async move {
            let proof = client
                .require_download_source(
                    &source.room,
                    source.team.as_deref(),
                    &source.post,
                    &source.file,
                )
                .await;
            Job::Download(Completion {
                epoch,
                id,
                progress: Progress::Checked {
                    prepared,
                    revision,
                    proof,
                },
            })
        });
        self.downloads.active.insert(id, transfer);
    }
}
