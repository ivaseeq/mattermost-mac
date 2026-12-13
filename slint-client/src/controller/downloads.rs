use super::{Controller, Job, navigation_is_current};
use crate::workspace::{Destination, Selection};
use mm_client::{FileError, PreparedDownload, Room, Team};
use std::{collections::HashMap, path::PathBuf};
use tokio::task::AbortHandle;

pub(super) struct Completion {
    epoch: u64,
    id: u64,
    intent: u64,
    selection: Selection,
    result: Result<PreparedDownload, FileError>,
}

struct Transfer {
    room: String,
    team: Option<String>,
    job: AbortHandle,
}

#[derive(Default)]
pub(super) struct Downloads {
    sequence: u64,
    active: HashMap<u64, Transfer>,
}

impl Downloads {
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
        self.cancel_where(|transfer| transfer.room == room);
    }

    pub(super) fn cancel_missing_teams(&mut self, teams: &[Team]) {
        self.cancel_where(|transfer| {
            transfer
                .team
                .as_ref()
                .is_some_and(|team| !teams.iter().any(|entry| &entry.id == team))
        });
    }

    pub(super) fn cancel_missing_rooms(&mut self, team: &str, rooms: &[Room]) {
        self.cancel_where(|transfer| {
            transfer.team.as_deref().is_none_or(|origin| origin == team)
                && !rooms.iter().any(|room| room.id == transfer.room)
        });
    }
}

impl Controller {
    pub(super) fn download(&mut self, key: Destination, file: String, path: PathBuf) {
        let selection = self.workspace.selection.clone();
        if selection.destination(key.root.is_some()).as_ref() != Some(&key)
            || self.denied.contains_key(&key.room)
        {
            return;
        }
        let visible = self
            .workspace
            .posts
            .iter()
            .chain(&self.workspace.replies)
            .chain(&self.root_post)
            .any(|post| {
                post.channel_id == key.room && post.files.iter().any(|entry| entry.id == file)
            });
        if !visible {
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
        let intent = self.intent;
        let epoch = self.epoch;
        self.downloads.sequence = self.downloads.sequence.wrapping_add(1);
        let id = self.downloads.sequence;
        let job = self.jobs.spawn(async move {
            Job::Download(Completion {
                epoch,
                id,
                intent,
                selection,
                result: client.prepare_download_file(&file, &path).await,
            })
        });
        self.downloads.active.insert(
            id,
            Transfer {
                room: key.room,
                team,
                job,
            },
        );
    }

    pub(super) fn complete_download(&mut self, completion: Completion) {
        if !self.current(completion.epoch) {
            return;
        }
        let Some(transfer) = self.downloads.active.remove(&completion.id) else {
            return;
        };
        if self.denied.contains_key(&transfer.room)
            || transfer
                .team
                .as_ref()
                .is_some_and(|team| !self.workspace.teams.iter().any(|entry| &entry.id == team))
        {
            return;
        }
        // The actor applies revocations and publishes the closed file in
        // separate turns. Do not await or hand the final rename to a task.
        match completion.result.and_then(PreparedDownload::publish) {
            Ok(()) => {}
            Err(error) if error.is_unauthorized() => self.expired(),
            Err(error)
                if self.workspace.selection.matches(&completion.selection)
                    && navigation_is_current(&self.navigation, completion.intent) =>
            {
                self.error = error.to_string()
            }
            Err(_) => {}
        }
    }
}
