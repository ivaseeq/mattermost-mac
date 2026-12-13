use super::channel_directory::MembershipAddStamp;
use super::{Controller, Directory, HISTORY_MAX, HISTORY_PAGE, Job, ONLINE_REFRESH};
use crate::navigation_history::Address;
use mm_client::{Client, Error, Post, Team};
use std::sync::atomic::Ordering;
use tokio::time::Instant;

pub(super) struct Completion {
    epoch: u64,
    intent: u64,
    membership: u64,
    membership_add: Option<MembershipAddStamp>,
    address: Address,
    result: Result<Box<Reading>, Failure>,
}

pub(super) struct Pending {
    room: String,
    changed: bool,
    tail_changed: bool,
}

enum Failure {
    RoomDenied,
    RemovedTeams(Vec<Team>),
    Request(Error),
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self::Request(error)
    }
}

fn channel_error(error: Error) -> Failure {
    if matches!(error.status(), Some(403 | 404)) {
        Failure::RoomDenied
    } else {
        Failure::Request(error)
    }
}

struct Reading {
    directory: Directory,
    posts: Vec<Post>,
    replies: Vec<Post>,
    parent: Option<Post>,
    anchor: Option<String>,
}

impl Controller {
    pub(super) fn mark_history_tail_changed(&mut self, room: &str) {
        if let Some(read) = &mut self.history_read
            && read.room == room
        {
            read.tail_changed = true;
        }
    }

    pub(super) fn mark_history_changed(&mut self, room: Option<&str>) {
        if let Some(read) = &mut self.history_read
            && room.is_none_or(|id| read.room == id)
        {
            read.changed = true;
        }
    }

    pub(super) fn history_address(&self) -> Option<Address> {
        let selected = &self.workspace.selection;
        let room = selected.room.as_ref()?;
        if self.view_ready.as_ref() != Some(selected) || self.denied.contains_key(room) {
            return None;
        }
        if let Some((intent, Some(address))) = &self.history_result
            && *intent == self.intent
            && address.team == selected.team
            && address.room == *room
            && address.thread == selected.root
        {
            return Some(address.clone());
        }
        Some(Address {
            team: selected.team.clone(),
            room: room.clone(),
            thread: selected.root.clone(),
            context: self.active_context.clone(),
        })
    }

    pub(super) fn open_history(&mut self, intent: u64, address: Address, anchor: Option<String>) {
        if self.navigation.load(Ordering::Acquire) != intent {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        if let Some(job) = self.open_job.take() {
            job.abort();
        }
        self.sidebar_target = None;
        self.history_read = None;
        if self.denied.contains_key(&address.room) {
            self.finish_history_error(intent);
            return;
        }
        let epoch = self.epoch;
        let membership = self.membership_revision;
        let membership_add = Some(self.membership_add_stamp(&address.team, &address.room));
        let known_teams: Vec<_> = self
            .workspace
            .teams
            .iter()
            .map(|team| team.id.clone())
            .collect();
        self.history_read = Some(Pending {
            room: address.room.clone(),
            changed: false,
            tail_changed: false,
        });
        self.open_job = Some(self.jobs.spawn(async move {
            let result = read(&client, &address, anchor, &known_teams)
                .await
                .map(Box::new);
            Job::History(Completion {
                epoch,
                intent,
                membership,
                membership_add,
                address,
                result,
            })
        }));
    }

    pub(super) fn complete_history(&mut self, job: Completion) {
        if !self.current(job.epoch) {
            return;
        }
        // A notification can supersede the route after HTTP completed. Apply
        // the session's access loss without settling or cancelling the new route.
        let current = self.navigation.load(Ordering::Acquire) == job.intent;
        let read = if current {
            self.open_job = None;
            self.history_read.take()
        } else {
            None
        };
        let same_access = job.membership == self.membership_revision;
        match job.result {
            Err(Failure::RoomDenied) => {
                if current {
                    self.finish_history_error(job.intent);
                }
                if !self.denied.contains_key(&job.address.room) {
                    self.reject_room_membership_with_stamp(
                        &job.address.room,
                        &job.address.team,
                        Some(job.membership),
                        job.membership_add.as_ref(),
                    );
                }
            }
            Err(Failure::RemovedTeams(teams)) if same_access => {
                if current {
                    self.finish_history_error(job.intent);
                }
                let selected = teams
                    .iter()
                    .find(|team| team.id == self.workspace.selection.team)
                    .or_else(|| teams.first())
                    .map(|team| team.id.clone())
                    .unwrap_or_default();
                self.invalidate_directory();
                self.retire_missing_teams(teams, selected);
            }
            _ if !current => {}
            Err(Failure::Request(error)) if error.is_unauthorized() => self.expired(),
            _ if !same_access
                || self.denied.contains_key(&job.address.room)
                || read.as_ref().is_some_and(|read| read.changed) =>
            {
                self.finish_history_error(job.intent);
                self.error = "This conversation changed. Try again.".into();
            }
            Ok(reading) => {
                self.install_history(job.intent, job.address, *reading);
                // An ordinary position remains useful for restoring the viewport.
                // A channel-view receipt has no cutoff, so first catch up to posts
                // announced while the destination was still being verified.
                self.receipt_needs_refresh = read.is_some_and(|read| read.tail_changed);
                self.view_dirty |= self.receipt_needs_refresh;
            }
            Err(Failure::Request(error)) if !matches!(error.status(), Some(403 | 404)) => {
                self.finish_history_error(job.intent);
                self.error = "Could not load this conversation. Try again.".into();
            }
            Err(_) => self.finish_history_error(job.intent),
        }
    }

    fn finish_history_error(&mut self, intent: u64) {
        self.intent = intent;
        self.history_result = Some((intent, None));
        self.error = "This conversation is no longer available.".into();
    }

    fn install_history(&mut self, intent: u64, address: Address, reading: Reading) {
        self.intent = intent;
        self.invalidate_directory();
        self.history.cancel();
        if let Some(job) = self.view_job.take() {
            job.abort();
        }
        if self.workspace.selection.team != address.team {
            self.favorites = None;
            self.cancel_favorites_read();
        }
        self.workspace.selection.team = reading.directory.selected;
        self.workspace.teams = reading.directory.teams;
        self.install_route_rooms(reading.directory.rooms, &address.room);
        self.workspace.select_room(Some(address.room.clone()));
        self.workspace.select_thread(address.thread.clone());
        self.workspace.posts = reading.posts;
        self.workspace.replies = reading.replies;
        self.root_post = reading.parent;
        self.active_context = address.context.as_ref().and(reading.anchor);
        self.history.reset(Some(address.room.clone()));
        self.history.requested = self.workspace.posts.len().clamp(HISTORY_PAGE, HISTORY_MAX);
        self.view_ready = Some(self.workspace.selection.clone());
        self.history_result = Some((intent, Some(address)));
        self.next_view = Instant::now() + ONLINE_REFRESH;
        self.error.clear();
        self.read_error.clear();
        self.observe_read_room();
        self.ensure_editors();
        if let Some(writer) = &self.writer {
            writer.flush();
        }
    }
}

async fn read(
    client: &Client,
    address: &Address,
    anchor: Option<String>,
    known_teams: &[String],
) -> Result<Reading, Failure> {
    // A successful teams response is authoritative even when the concurrent
    // rooms request is still blocked. Publish the loss before any fallback.
    let teams = async {
        let teams = client.teams().await?;
        if known_teams
            .iter()
            .any(|id| !teams.iter().any(|team| &team.id == id))
            || !teams.iter().any(|team| team.id == address.team)
        {
            return Err(Failure::RemovedTeams(teams));
        }
        Ok(teams)
    };
    let rooms = async {
        // A failing room list cannot establish whether the team still exists.
        // Preserve that error until the independent teams read has settled.
        match client.rooms(&address.team).await {
            Ok(rooms) if !rooms.iter().any(|room| room.id == address.room) => {
                Err(Failure::RoomDenied)
            }
            Err(error) if error.is_unauthorized() => Err(Failure::Request(error)),
            result => Ok(result),
        }
    };
    let (teams, rooms) = tokio::try_join!(teams, rooms)?;
    let rooms = rooms?;
    let timeline = async {
        if let Some(context) = &address.context {
            let (posts, missing) = client
                .refresh_anchored_timeline(&address.room, context)
                .await
                .map_err(channel_error)?;
            Ok::<_, Failure>((posts, (!missing).then(|| context.clone())))
        } else {
            // A viewport bookmark is a position in the live timeline. Keep
            // a contiguous tail for paging, refresh and visibility receipts.
            let mut posts = client.posts(&address.room).await.map_err(channel_error)?;
            if posts.len() >= HISTORY_PAGE
                && let Some(id) = &anchor
                && !posts.iter().any(|post| &post.id == id)
            {
                posts = client
                    .history_window(&address.room, HISTORY_MAX)
                    .await
                    .map_err(channel_error)?;
            }
            Ok((posts, None))
        }
    };
    let thread = async {
        let Some(root) = &address.thread else {
            return Ok((None, Vec::new()));
        };
        let mut posts = client.thread(root).await?;
        let parent = posts
            .iter()
            .find(|post| {
                post.id == *root && post.channel_id == address.room && post.root_id.is_empty()
            })
            .cloned()
            .ok_or(Error::InvalidResponse)?;
        posts.retain(|post| post.channel_id == address.room && post.root_id == *root);
        Ok::<_, Failure>((Some(parent), posts))
    };
    let ((posts, anchor), (parent, replies)) = tokio::try_join!(timeline, thread)?;
    client
        .require_membership(&address.room)
        .await
        .map_err(channel_error)?;
    Ok(Reading {
        directory: Directory {
            teams,
            rooms,
            selected: address.team.clone(),
        },
        posts,
        replies,
        parent,
        anchor,
    })
}

#[cfg(test)]
#[path = "route_tests.rs"]
mod route_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::tests::directory_fixture;

    #[tokio::test]
    async fn superseding_a_loaded_history_route_keeps_the_active_conversation() {
        use tokio::{io::AsyncWriteExt, net::TcpListener, time::timeout};

        let mut controller = Controller::default();
        controller.install_directory(directory_fixture("alpha", &["current", "old"]));
        controller.client = Some(timeout(std::time::Duration::from_secs(5), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/", listener.local_addr().unwrap());
            let fixture = async {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (request, _) = crate::controller::send_tests::request_with_headers(&mut socket).await;
                assert!(request.starts_with("GET /api/v4/users/me HTTP/1.1"));
                let body = r#"{"id":"viewer","username":"fixture"}"#;
                socket.write_all(format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                ).as_bytes()).await.unwrap();
            };
            let ((), client) = tokio::join!(fixture, Client::resume(&url, "fixture-token"));
            client.unwrap()
        }).await.unwrap());
        let address = Address {
            team: "alpha".into(),
            room: "old".into(),
            thread: None,
            context: None,
        };
        controller.navigation.store(2, Ordering::Release);
        let reading = || Reading {
            directory: directory_fixture("alpha", &["current", "old"]),
            posts: Vec::new(),
            replies: Vec::new(),
            parent: None,
            anchor: None,
        };
        controller.complete_history(Completion {
            epoch: controller.epoch,
            intent: 1,
            membership: controller.membership_revision,
            membership_add: None,
            address: address.clone(),
            result: Ok(Box::new(reading())),
        });
        assert_eq!(
            controller.workspace.selection.room.as_deref(),
            Some("current")
        );
        assert!(controller.history_result.is_none());
        controller.complete_history(Completion {
            epoch: controller.epoch,
            intent: 2,
            membership: controller.membership_revision,
            membership_add: None,
            address: address.clone(),
            result: Ok(Box::new(reading())),
        });
        assert_eq!(controller.history_address().as_ref(), Some(&address));
    }
}
