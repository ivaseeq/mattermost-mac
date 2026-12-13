use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    time::Duration,
};

use mm_client::{Client, FollowedPage};
use slint::{ComponentHandle, FilterModel, Model, ModelRc, VecModel};
use tokio::{runtime::Handle, task::AbortHandle};

use crate::{FollowedRow, Postroom, ThreadInbox};

#[derive(Clone, Copy, Eq, PartialEq)]
enum InboxFilter {
    All,
    Unread,
    Mentions,
}

impl InboxFilter {
    fn from_key(key: &str) -> Option<Self> {
        match key {
            "all" => Some(Self::All),
            "unread" => Some(Self::Unread),
            "mentions" => Some(Self::Mentions),
            _ => None,
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Unread => "unread",
            Self::Mentions => "mentions",
        }
    }

    fn includes(self, replies: i32, mentions: i32) -> bool {
        match self {
            Self::All => true,
            Self::Unread => replies > 0 || mentions > 0,
            Self::Mentions => mentions > 0,
        }
    }
}

/// Prefer the next row at the old position, then the previous row.
fn replacement_index(previous: usize, remaining: usize) -> Option<usize> {
    remaining.checked_sub(1).map(|last| previous.min(last))
}

#[derive(Clone, Copy)]
enum Receipt {
    Read(u64),
    Unread,
}

impl Receipt {
    fn notice(self, updated: &mm_client::ThreadReadState) -> &'static str {
        match self {
            Self::Unread if updated.unread_replies == 0 && updated.unread_mentions == 0 => {
                "No unread replies were reported. Refresh the thread list to check its state."
            }
            Self::Unread => "Thread marked unread.",
            Self::Read(_) if updated.unread_replies == 0 && updated.unread_mentions == 0 => {
                "Thread marked read."
            }
            Self::Read(_) if updated.unread_replies == 0 => {
                "Replies are read. Mattermost still reports unread mentions."
            }
            Self::Read(_) => "Marked earlier replies read. Newer replies remain unread.",
        }
    }
}

struct PendingReceipt {
    epoch: u64,
    team: String,
    root: String,
    abort: AbortHandle,
}

type Session = Box<dyn Fn() -> Option<(Client, u64)>>;

pub struct Inbox {
    window: slint::Weak<Postroom>,
    runtime: Handle,
    session: Session,
    open: Box<dyn Fn(String)>,
    model: Rc<VecModel<FollowedRow>>,
    filter: Cell<InboxFilter>,
    team: RefCell<String>,
    cursor: RefCell<Option<String>>,
    list_revision: Cell<u64>,
    follow_revision: Cell<u64>,
    cutoffs: RefCell<HashMap<String, u64>>,
    receipt_revision: Cell<u64>,
    receipt_job: RefCell<Option<PendingReceipt>>,
    live_dirty: Cell<bool>,
    live_timer: Cell<bool>,
    paged: Cell<bool>,
}

pub fn wire(
    window: &Postroom,
    runtime: Handle,
    session: impl Fn() -> Option<(Client, u64)> + 'static,
    open: impl Fn(String) + 'static,
) -> Rc<Inbox> {
    let inbox = Rc::new(Inbox {
        window: window.as_weak(),
        runtime,
        session: Box::new(session),
        open: Box::new(open),
        model: Rc::new(VecModel::default()),
        filter: Cell::new(InboxFilter::All),
        team: RefCell::default(),
        cursor: RefCell::default(),
        list_revision: Cell::default(),
        follow_revision: Cell::default(),
        cutoffs: RefCell::default(),
        receipt_revision: Cell::default(),
        receipt_job: RefCell::default(),
        live_dirty: Cell::default(),
        live_timer: Cell::default(),
        paged: Cell::default(),
    });
    let global = window.global::<ThreadInbox>();
    global.set_rows(ModelRc::from(inbox.model.clone()));
    let work = inbox.clone();
    global.on_show(move |team| work.show(team.into()));
    let work = inbox.clone();
    global.on_close(move || work.close());
    let work = inbox.clone();
    global.on_open(move |id| {
        let Some(window) = work.window.upgrade() else {
            return;
        };
        let global = window.global::<ThreadInbox>();
        if global.get_visible()
            && work.is_selected_team(&window)
            && row_index(&global.get_rows(), id.as_str()).is_some()
        {
            work.close();
            (work.open)(id.into());
        }
    });
    let work = inbox.clone();
    global.on_set_filter(move |key| {
        if let Some(filter) = InboxFilter::from_key(key.as_str()) {
            work.set_filter(filter);
        }
    });
    let work = inbox.clone();
    global.on_load_more(move || work.fetch(true));
    let work = inbox.clone();
    global.on_refresh(move || {
        work.paged.set(false);
        work.fetch(false);
    });
    let work = inbox.clone();
    global.on_mark_read(move |id| work.mark(id.into(), false));
    let work = inbox.clone();
    global.on_mark_unread(move |id| work.mark(id.into(), true));
    let work = inbox.clone();
    global.on_adjacent_unread(move |from, direction| {
        work.window.upgrade().map_or(-1, |window| {
            adjacent_unread(&window.global::<ThreadInbox>().get_rows(), from, direction)
        })
    });
    let work = inbox.clone();
    global.on_context(move |team, root| work.follow(team.into(), root.into(), None));
    let work = inbox.clone();
    global.on_toggle(move |team, root| {
        let Some(window) = work.window.upgrade() else {
            return;
        };
        match window.global::<ThreadInbox>().get_follow_state().as_str() {
            "followed" => work.follow(team.into(), root.into(), Some(false)),
            "not-followed" => work.follow(team.into(), root.into(), Some(true)),
            "error" => work.follow(team.into(), root.into(), None),
            _ => {}
        }
    });
    inbox
}

fn row_index(rows: &impl Model<Data = FollowedRow>, root: &str) -> Option<usize> {
    (0..rows.row_count()).find(|&index| {
        rows.row_data(index)
            .is_some_and(|row| row.id.as_str() == root)
    })
}

fn adjacent_unread(rows: &impl Model<Data = FollowedRow>, from: i32, direction: i32) -> i32 {
    let end = i32::try_from(rows.row_count()).unwrap_or(i32::MAX);
    if !matches!(direction, -1 | 1) || !(-1..=end).contains(&from) {
        return -1;
    }
    let mut index = from.saturating_add(direction);
    while (0..end).contains(&index) {
        if rows
            .row_data(index as usize)
            .is_some_and(|row| row.is_unread())
        {
            return index;
        }
        index += direction;
    }
    -1
}

impl Inbox {
    fn advance(revision: &Cell<u64>) -> u64 {
        let next = revision.get().wrapping_add(1);
        revision.set(next);
        next
    }

    fn set_filter(&self, filter: InboxFilter) {
        if self.filter.replace(filter) == filter {
            return;
        }
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let global = window.global::<ThreadInbox>();
        let loaded = ModelRc::from(self.model.clone());
        let rows = if filter == InboxFilter::All {
            loaded
        } else {
            ModelRc::new(FilterModel::new(loaded, move |row: &FollowedRow| {
                filter.includes(row.unread_replies, row.unread_mentions)
            }))
        };
        global.set_receipt_focus("".into());
        global.set_rows(rows);
        global.set_filter_key(filter.key().into());
    }

    fn clear_list(&self) {
        Self::advance(&self.list_revision);
        self.model.set_vec(Vec::new());
        self.set_filter(InboxFilter::All);
        self.cursor.replace(None);
        self.cutoffs.borrow_mut().clear();
        self.paged.set(false);
        self.live_dirty.set(false);
        if let Some(window) = self.window.upgrade() {
            window.global::<ThreadInbox>().set_receipt_focus("".into());
        }
    }

    fn cancel_receipt(&self) {
        Self::advance(&self.receipt_revision);
        if let Some(job) = self.receipt_job.borrow_mut().take() {
            job.abort.abort();
        }
        if let Some(window) = self.window.upgrade() {
            window.global::<ThreadInbox>().set_marking("".into());
        }
    }

    pub fn close(&self) {
        // The selected receipt belongs to the account and thread, not the popup.
        // A team switch is also wired to Close in Slint, so fence that scope separately.
        if self.receipt_job.borrow().is_some()
            && self
                .window
                .upgrade()
                .is_some_and(|window| !self.is_selected_team(&window))
        {
            self.cancel_receipt();
        }
        self.clear_list();
        if let Some(window) = self.window.upgrade() {
            let global = window.global::<ThreadInbox>();
            global.set_visible(false);
            global.set_error_text("".into());
            global.set_marking("".into());
            global.set_more(false);
            global.set_busy(false);
        }
    }

    pub fn retire_list(&self) {
        // A receipt can outlive the panel, but not its access grant.
        self.cancel_receipt();
        self.close();
    }

    pub fn reset(&self) {
        self.retire_list();
        Self::advance(&self.follow_revision);
        if let Some(window) = self.window.upgrade() {
            let global = window.global::<ThreadInbox>();
            global.set_follow_state("".into());
            global.set_marking("".into());
            global.set_notice("".into());
        }
    }

    pub fn invalidate_membership(self: &Rc<Self>) {
        self.cancel_receipt();
        if let Some(window) = self.window.upgrade()
            && window.global::<ThreadInbox>().get_visible()
        {
            self.show(window.get_selected_team().into());
        }
    }

    fn is_selected_team(&self, window: &Postroom) -> bool {
        window.get_selected_team().as_str() == self.team.borrow().as_str()
    }

    fn show(self: &Rc<Self>, team: String) {
        let Some((_, epoch)) = (self.session)().filter(|_| !team.is_empty()) else {
            self.reset();
            return;
        };
        if self
            .receipt_job
            .borrow()
            .as_ref()
            .is_some_and(|pending| pending.epoch != epoch || pending.team != team)
        {
            self.cancel_receipt();
        }
        let Some(window) = self.window.upgrade() else {
            return;
        };
        self.clear_list();
        self.team.replace(team);
        let global = window.global::<ThreadInbox>();
        global.set_visible(true);
        global.set_marking(
            self.receipt_job
                .borrow()
                .as_ref()
                .map_or("", |pending| pending.root.as_str())
                .into(),
        );
        global.set_notice("".into());
        global.set_more(false);
        self.fetch(false);
    }

    fn fetch(self: &Rc<Self>, more: bool) {
        let Some((client, epoch)) = (self.session)() else {
            return;
        };
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let global = window.global::<ThreadInbox>();
        if !global.get_visible() || !self.is_selected_team(&window) || (more && global.get_busy()) {
            return;
        }
        let before = if more {
            let Some(cursor) = self.cursor.borrow().clone() else {
                return;
            };
            Some(cursor)
        } else {
            None
        };
        let team = self.team.borrow().clone();
        let revision = Self::advance(&self.list_revision);
        global.set_busy(true);
        global.set_error_text("".into());
        if !more {
            self.live_dirty.set(false);
        }
        let task = self
            .runtime
            .spawn(async move { client.followed_threads(&team, before.as_deref()).await });
        let work = self.clone();
        let _ = slint::spawn_local(async move {
            let result = task.await;
            if (work.session)().map(|(_, e)| e) != Some(epoch) {
                return;
            }
            work.finish_fetch(revision, more, result);
        });
    }

    fn finish_fetch(
        self: &Rc<Self>,
        revision: u64,
        more: bool,
        result: Result<mm_client::Result<FollowedPage>, tokio::task::JoinError>,
    ) {
        if self.list_revision.get() != revision {
            return;
        }
        let Some(window) = self.window.upgrade() else {
            return;
        };
        if !self.is_selected_team(&window) {
            self.close();
            return;
        }
        let global = window.global::<ThreadInbox>();
        global.set_busy(false);
        match result {
            Ok(Ok(page)) => self.install(page, more),
            Ok(Err(error)) => global.set_error_text(error.to_string().into()),
            Err(_) => global.set_error_text("Could not load followed threads.".into()),
        }
        self.schedule_live();
    }

    fn install(&self, page: FollowedPage, append: bool) {
        self.cursor.replace(page.older_than);
        self.paged.set(append);
        let mut rows = Vec::new();
        if !append {
            self.cutoffs.borrow_mut().clear();
        }
        for thread in page.threads {
            self.cutoffs
                .borrow_mut()
                .insert(thread.root.id.clone(), thread.last_reply_at);
            let snippet: String = thread.root.body.chars().take(180).collect();
            rows.push(FollowedRow {
                id: thread.root.id.into(),
                author: thread.root.author.into(),
                room: thread.room_name.into(),
                body: snippet.into(),
                unread_replies: count(thread.unread_replies),
                unread_mentions: count(thread.unread_mentions),
                has_replies: thread.last_reply_at > 0,
            });
        }
        // Leave surviving rows mounted and in place on a live refresh, so an
        // incoming message cannot move a keyboard user's target under focus.
        let mut incoming: HashMap<_, _> = rows
            .iter()
            .map(|row| (row.id.clone(), row.clone()))
            .collect();
        for i in (0..self.model.row_count()).rev() {
            let Some(before) = self.model.row_data(i) else {
                continue;
            };
            if let Some(after) = incoming.remove(&before.id) {
                if before != after {
                    self.model.set_row_data(i, after);
                }
            } else if !append {
                self.model.remove(i);
            }
        }
        for row in rows {
            if incoming.remove(&row.id).is_some() {
                self.model.push(row);
            }
        }
        if let Some(window) = self.window.upgrade() {
            window
                .global::<ThreadInbox>()
                .set_more(self.cursor.borrow().is_some());
        }
    }

    pub fn invalidate_live(self: &Rc<Self>) {
        if self
            .window
            .upgrade()
            .is_some_and(|w| w.global::<ThreadInbox>().get_visible())
        {
            self.live_dirty.set(true);
            self.schedule_live();
        }
    }

    fn schedule_live(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let global = window.global::<ThreadInbox>();
        if !global.get_visible()
            || global.get_busy()
            || !global.get_marking().is_empty()
            || self.paged.get()
            || !self.live_dirty.get()
            || self.live_timer.replace(true)
        {
            return;
        }
        let work = self.clone();
        slint::Timer::single_shot(Duration::from_millis(500), move || {
            work.live_timer.set(false);
            if let Some(window) = work.window.upgrade() {
                let global = window.global::<ThreadInbox>();
                if global.get_visible()
                    && !global.get_busy()
                    && global.get_marking().is_empty()
                    && !work.paged.get()
                    && work.live_dirty.get()
                {
                    work.fetch(false);
                }
            }
        });
    }

    fn receipt_for(&self, root: &str, unread: bool) -> Option<Receipt> {
        let row = (0..self.model.row_count())
            .filter_map(|i| self.model.row_data(i))
            .find(|row| row.id.as_str() == root)?;
        let through = self
            .cutoffs
            .borrow()
            .get(root)
            .copied()
            .filter(|time| *time > 0)?;
        if unread != row.is_unread() {
            Some(if unread {
                Receipt::Unread
            } else {
                Receipt::Read(through)
            })
        } else {
            None
        }
    }

    fn mark(self: &Rc<Self>, root: String, unread: bool) {
        let Some((client, epoch)) = (self.session)() else {
            return;
        };
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let global = window.global::<ThreadInbox>();
        if !global.get_visible()
            || global.get_busy()
            || self.receipt_job.borrow().is_some()
            || !self.is_selected_team(&window)
            || row_index(&global.get_rows(), &root).is_none()
        {
            return;
        }
        let Some(receipt) = self.receipt_for(&root, unread) else {
            return;
        };
        global.set_marking(root.as_str().into());
        global.set_notice("".into());
        global.set_error_text("".into());
        let revision = Self::advance(&self.receipt_revision);
        let origin_view = self.list_revision.get();
        let team = self.team.borrow().clone();
        let job_team = team.clone();
        let job_root = root.clone();
        let task = self.runtime.spawn(async move {
            match receipt {
                Receipt::Read(through) => {
                    client
                        .mark_followed_thread_read_through(&job_team, &job_root, through)
                        .await
                }
                Receipt::Unread => {
                    client
                        .mark_followed_thread_unread(&job_team, &job_root)
                        .await
                }
            }
        });
        self.receipt_job.replace(Some(PendingReceipt {
            epoch,
            team,
            root: root.clone(),
            abort: task.abort_handle(),
        }));
        let work = self.clone();
        if slint::spawn_local(async move {
            let result = task.await;
            if work.receipt_revision.get() != revision
                || (work.session)().map(|(_, e)| e) != Some(epoch)
            {
                return;
            }
            work.receipt_job.replace(None);
            let Some(window) = work.window.upgrade() else {
                return;
            };
            let global = window.global::<ThreadInbox>();
            global.set_marking("".into());
            if global.get_visible() && work.is_selected_team(&window) {
                if work.list_revision.get() != origin_view {
                    // A reopened pane obtains fresh data without inheriting this result or notice.
                    work.invalidate_live();
                    return;
                }
                work.preserve_receipt_focus(&root, || match result {
                    Ok(Ok(updated)) => {
                        work.apply_receipt(&root, receipt, &updated);
                        global.set_notice(receipt.notice(&updated).into());
                    }
                    Ok(Err(error)) => {
                        if matches!(error.status(), Some(403 | 404)) {
                            work.remove_receipt_row(&root);
                        }
                        global.set_error_text(
                            format!(
                                "Could not confirm {}. {error}",
                                if unread { "Mark unread" } else { "Mark read" }
                            )
                            .into(),
                        );
                    }
                    Err(_) => global.set_error_text(
                        if unread {
                            "Could not confirm Mark unread."
                        } else {
                            "Could not confirm Mark read."
                        }
                        .into(),
                    ),
                });
            }
            work.schedule_live();
        })
        .is_err()
        {
            self.cancel_receipt();
            global.set_error_text("Could not start the thread receipt request.".into());
        }
    }

    fn preserve_receipt_focus(&self, root: &str, update: impl FnOnce()) {
        let Some(window) = self.window.upgrade() else {
            update();
            return;
        };
        let global = window.global::<ThreadInbox>();
        let previous = (global.get_receipt_focus().as_str() == root)
            .then(|| row_index(&global.get_rows(), root))
            .flatten();
        global.set_receipt_focus("".into());
        update();
        let rows = global.get_rows();
        if let Some(previous) = previous
            && row_index(&rows, root).is_none()
        {
            let next = replacement_index(previous, rows.row_count())
                .and_then(|index| i32::try_from(index).ok())
                .unwrap_or(-1);
            global.set_focus_index(next);
            global.set_focus_revision(global.get_focus_revision().wrapping_add(1));
        }
    }

    fn remove_receipt_row(&self, root: &str) {
        let index = (0..self.model.row_count()).find(|&index| {
            self.model
                .row_data(index)
                .is_some_and(|row| row.id.as_str() == root)
        });
        if let Some(index) = index {
            self.model.remove(index);
        }
        self.cutoffs.borrow_mut().remove(root);
    }

    fn apply_receipt(&self, root: &str, receipt: Receipt, updated: &mm_client::ThreadReadState) {
        for i in 0..self.model.row_count() {
            if let Some(mut row) = self.model.row_data(i).filter(|row| row.id.as_str() == root) {
                row.unread_replies = count(updated.unread_replies);
                row.unread_mentions = count(updated.unread_mentions);
                self.model.set_row_data(i, row);
                // An unread receipt never advances the displayed cutoff. A newer
                // reply must appear in inbox data before a later read can cover it.
                if let Receipt::Read(through) = receipt
                    && updated.last_reply_at <= through
                {
                    self.cutoffs
                        .borrow_mut()
                        .insert(root.to_owned(), updated.last_reply_at);
                }
                break;
            }
        }
    }

    fn follow(self: &Rc<Self>, team: String, root: String, intent: Option<bool>) {
        let revision = Self::advance(&self.follow_revision);
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let global = window.global::<ThreadInbox>();
        if team.is_empty() || root.is_empty() {
            global.set_follow_state("".into());
            return;
        }
        let Some((client, epoch)) = (self.session)() else {
            return;
        };
        if intent == Some(false)
            && self
                .receipt_job
                .borrow()
                .as_ref()
                .is_some_and(|pending| pending.team == team && pending.root == root)
        {
            self.cancel_receipt();
        }
        global.set_follow_state(
            if intent.is_some() {
                "changing"
            } else {
                "checking"
            }
            .into(),
        );
        let task = self.runtime.spawn(async move {
            if let Some(follow) = intent {
                client.set_thread_following(&team, &root, follow).await?;
                Ok(follow)
            } else {
                client.is_following_thread(&team, &root).await
            }
        });
        let work = self.clone();
        let _ = slint::spawn_local(async move {
            let result = task.await;
            if work.follow_revision.get() != revision
                || (work.session)().map(|(_, e)| e) != Some(epoch)
            {
                return;
            }
            let Some(window) = work.window.upgrade() else {
                return;
            };
            window.global::<ThreadInbox>().set_follow_state(
                match result {
                    Ok(Ok(true)) => "followed",
                    Ok(Ok(false)) => "not-followed",
                    _ => "error",
                }
                .into(),
            );
        });
    }
}

fn count(value: u32) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}

impl FollowedRow {
    fn is_unread(&self) -> bool {
        self.unread_replies > 0 || self.unread_mentions > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receipt_distinguishes_a_boundary_mention_from_a_later_reply() {
        let mut ack = mm_client::ThreadReadState {
            last_reply_at: 100,
            unread_replies: 0,
            unread_mentions: 1,
        };
        let action = Receipt::Read(100);
        assert_eq!(
            action.notice(&ack),
            "Replies are read. Mattermost still reports unread mentions."
        );
        assert!(InboxFilter::Mentions.includes(0, 1));
        assert!(InboxFilter::Unread.includes(0, 1));
        ack.unread_mentions = 0;
        assert_eq!(action.notice(&ack), "Thread marked read.");
        ack.last_reply_at = 101;
        ack.unread_replies = 1;
        assert_eq!(
            action.notice(&ack),
            "Marked earlier replies read. Newer replies remain unread."
        );
    }

    #[test]
    fn unread_labels_preserve_both_server_counters_and_follow_the_language() {
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        let label = |replies, mentions| {
            ui.global::<ThreadInbox>()
                .invoke_unread_label(replies, mentions)
        };
        slint::select_bundled_translation("en").unwrap();
        assert_eq!(label(0, 0), "");
        assert_eq!(label(1, 0), "1 unread reply");
        assert_eq!(label(5, 0), "5 unread replies");
        assert_eq!(label(0, 1), "1 mention");
        assert_eq!(label(0, 2), "2 mentions");
        assert_eq!(label(4, 1), "4 unread · 1 mention");
        assert_eq!(label(8, 2), "8 unread · 2 mentions");
        slint::select_bundled_translation("ru").unwrap();
        for (n, expected) in [
            (1, "1 непрочитанный ответ"),
            (2, "2 непрочитанных ответа"),
            (5, "5 непрочитанных ответов"),
            (11, "11 непрочитанных ответов"),
            (21, "21 непрочитанный ответ"),
            (112, "112 непрочитанных ответов"),
        ] {
            assert_eq!(label(n, 0), expected);
        }
        assert_eq!(label(1, 1), "1 новый · 1 упоминание");
        assert_eq!(label(4, 2), "4 новых · 2 упоминания");
        for (n, expected) in [
            (1, "1 упоминание"),
            (2, "2 упоминания"),
            (11, "11 упоминаний"),
            (21, "21 упоминание"),
        ] {
            assert_eq!(label(0, n), expected);
        }
        let mention_only = FollowedRow {
            unread_mentions: 1,
            ..Default::default()
        };
        assert!(mention_only.is_unread());
        assert_eq!(count(u32::MAX), i32::MAX);
        slint::select_bundled_translation("en").unwrap();
        assert_eq!(label(1, 0), "1 unread reply");
    }
}

#[cfg(test)]
mod keyboard_tests {
    use super::*;
    use slint::platform::WindowEvent;

    fn press(ui: &Postroom, key: &str) {
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(32));
    }

    #[test]
    fn closing_or_opening_another_thread_keeps_a_held_receipt_but_revocation_cancels_it() {
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.set_selected_team("team".into());
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let opened = Rc::new(RefCell::new(Vec::new()));
        let captured = opened.clone();
        let inbox = wire(
            &ui,
            runtime.handle().clone(),
            || None,
            move |root| captured.borrow_mut().push(root),
        );
        inbox.team.replace("team".into());
        let global = ui.global::<ThreadInbox>();

        for (receipt, open_other) in [
            (Receipt::Unread, false),
            (Receipt::Unread, true),
            (Receipt::Read(100), false),
            (Receipt::Read(100), true),
        ] {
            inbox.model.set_vec(vec![
                FollowedRow {
                    id: "target".into(),
                    unread_replies: i32::from(matches!(receipt, Receipt::Read(_))),
                    ..Default::default()
                },
                FollowedRow {
                    id: "other".into(),
                    ..Default::default()
                },
            ]);
            inbox.cutoffs.borrow_mut().insert("target".into(), 100);
            assert!(
                inbox
                    .receipt_for("target", matches!(receipt, Receipt::Unread))
                    .is_some()
            );
            global.set_visible(true);
            let (release, held_get) = tokio::sync::oneshot::channel();
            let held = runtime.spawn(async move { held_get.await.unwrap() });
            inbox.receipt_job.replace(Some(PendingReceipt {
                epoch: 1,
                team: "team".into(),
                root: "target".into(),
                abort: held.abort_handle(),
            }));
            let origin_view = inbox.list_revision.get();
            let operation = inbox.receipt_revision.get();
            if open_other {
                global.invoke_open("other".into());
            } else {
                global.invoke_close();
            }
            assert_ne!(inbox.list_revision.get(), origin_view);
            assert_eq!(inbox.receipt_revision.get(), operation);
            assert!(inbox.receipt_job.borrow().is_some());
            assert!(!global.get_visible());
            assert_eq!(inbox.model.row_count(), 0);
            release.send(()).unwrap();
            runtime.block_on(held).unwrap();
            inbox.receipt_job.replace(None);
        }
        assert_eq!(opened.borrow().as_slice(), ["other", "other"]);

        let held = runtime.spawn(std::future::pending::<()>());
        inbox.receipt_job.replace(Some(PendingReceipt {
            epoch: 1,
            team: "team".into(),
            root: "target".into(),
            abort: held.abort_handle(),
        }));
        inbox.invalidate_membership();
        assert!(runtime.block_on(held).unwrap_err().is_cancelled());
        assert!(inbox.receipt_job.borrow().is_none());
    }

    #[test]
    fn acknowledged_unread_updates_only_the_selected_root_and_keeps_the_read_cutoff() {
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let inbox = wire(&ui, runtime.handle().clone(), || None, |_| {});
        inbox.model.set_vec(
            ["target", "neighbor", "empty"]
                .into_iter()
                .map(|id| FollowedRow {
                    id: id.into(),
                    ..Default::default()
                })
                .collect::<Vec<_>>(),
        );
        inbox
            .cutoffs
            .borrow_mut()
            .extend([("target".into(), 100), ("neighbor".into(), 110)]);
        assert!(matches!(
            inbox.receipt_for("target", true),
            Some(Receipt::Unread)
        ));
        assert!(inbox.receipt_for("target", false).is_none());
        assert!(inbox.receipt_for("empty", true).is_none());
        assert!(inbox.receipt_for("missing", true).is_none());

        inbox.apply_receipt(
            "target",
            Receipt::Unread,
            &mm_client::ThreadReadState {
                unread_replies: 2,
                unread_mentions: 0,
                last_reply_at: 120,
            },
        );
        assert_eq!(inbox.model.row_data(0).unwrap().unread_replies, 2);
        assert!(!inbox.model.row_data(1).unwrap().is_unread());
        assert!(inbox.receipt_for("target", true).is_none());
        assert!(matches!(
            inbox.receipt_for("target", false),
            Some(Receipt::Read(100))
        ));
    }

    #[test]
    fn triage_scrolls_to_an_unread_target_and_never_marks_on_open() {
        i_slint_backend_testing::init_no_event_loop();
        for (width, height, theme) in [
            (1180, 620, "light"),
            (640, 500, "light"),
            (640, 500, "dark"),
        ] {
            exercise_triage(width, height, theme);
        }
    }

    fn exercise_triage(width: u32, height: u32, theme: &str) {
        const MULTILINE: &str =
            "Item 20 has a longer preview\nA second line remains in the preview";
        let ui = Postroom::new().unwrap();
        ui.global::<crate::AppearanceSettings>()
            .set_theme(theme.into());
        ui.window()
            .set_size(slint::PhysicalSize::new(width, height));
        ui.show().unwrap();
        ui.set_signed_in(true);
        ui.set_selected_room("room".into());
        let rows = Rc::new(VecModel::from(
            (0..30)
                .map(|i| FollowedRow {
                    id: format!("row-{i}").into(),
                    room: "Triage".into(),
                    author: "Test".into(),
                    body: if i == 20 {
                        MULTILINE.into()
                    } else {
                        format!("Item {i}").into()
                    },
                    has_replies: true,
                    unread_replies: i32::from(i == 20),
                    unread_mentions: i32::from(i == 2),
                })
                .collect::<Vec<_>>(),
        ));
        assert_eq!(adjacent_unread(rows.as_ref(), -1, 1), 2);
        assert_eq!(adjacent_unread(rows.as_ref(), 2, 1), 20);
        assert_eq!(adjacent_unread(rows.as_ref(), 20, 1), -1);
        assert_eq!(adjacent_unread(rows.as_ref(), 30, -1), 20);
        let global = ui.global::<ThreadInbox>();
        global.set_rows(ModelRc::from(rows.clone()));
        global.on_adjacent_unread(move |from, dir| adjacent_unread(rows.as_ref(), from, dir));
        let opened = Rc::new(RefCell::new(Vec::new()));
        let observed = opened.clone();
        global.on_open(move |id| observed.borrow_mut().push(id));
        let marked = Rc::new(RefCell::new(Vec::new()));
        let observed = marked.clone();
        global.on_mark_read(move |id| observed.borrow_mut().push(id));
        let marked_unread = Rc::new(RefCell::new(Vec::new()));
        let observed = marked_unread.clone();
        global.on_mark_unread(move |id| observed.borrow_mut().push(id));
        let target = ui.as_weak();
        global.on_close(move || target.unwrap().global::<ThreadInbox>().set_visible(false));
        global.set_visible(true);
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(32));

        let focused = || {
            i_slint_core::window::WindowInner::from_pub(ui.window())
                .focus_item
                .borrow()
                .upgrade()
                .and_then(|item| {
                    item.accessible_string_property(
                        i_slint_core::accessibility::AccessibleStringProperty::Label,
                    )
                })
                .unwrap_or_default()
        };
        // The list viewport itself can take a Tab stop before the row.
        // Activate only the exact action that is currently focused.
        let mut path = vec![focused()];
        for _ in 0..8 {
            press(&ui, "\t");
            path.push(focused());
            if focused() == "Mark thread unread · Triage · Item 0" {
                break;
            }
        }
        assert_eq!(
            focused(),
            "Mark thread unread · Triage · Item 0",
            "focus path: {path:?}"
        );
        assert!(
            path.iter()
                .any(|label| label == "Open followed thread: Triage · Item 0"),
            "Tab skipped the row's open action: {path:?}"
        );
        assert!(marked_unread.borrow().is_empty());
        press(&ui, "\n");
        assert_eq!(marked_unread.borrow().as_slice(), ["row-0"]);
        assert!(opened.borrow().is_empty());
        assert!(marked.borrow().is_empty());

        press(&ui, "\u{f701}"); // Down from row 0 goes to row 2.
        assert_eq!(focused(), "Open followed thread: Triage · Item 2");
        press(&ui, "\u{f701}"); // Skip the read rows to off-screen row 20.
        press(&ui, "\u{f701}"); // Boundary does not wrap.
        assert_eq!(
            focused(),
            format!("Open followed thread: Triage · {MULTILINE}")
        );
        assert!(opened.borrow().is_empty());
        assert!(marked.borrow().is_empty());
        press(&ui, "\n");
        assert_eq!(opened.borrow().as_slice(), ["row-20"]);
        assert!(marked.borrow().is_empty());
        press(&ui, "\t");
        press(&ui, "\n");
        assert_eq!(marked.borrow().as_slice(), ["row-20"]);
        press(&ui, "\u{f700}");
        press(&ui, "\n");
        assert_eq!(opened.borrow().as_slice(), ["row-20", "row-2"]);
        press(&ui, "\u{1b}");
        assert!(!global.get_visible());

        // Reach the real channel composer by Tab only, independent of the
        // number of visible toolbar controls. Unfocused controls ignore "a".
        for _ in 0..40 {
            press(&ui, "\t");
            press(&ui, "a");
            if !ui.get_draft().is_empty() {
                break;
            }
        }
        assert_eq!(ui.get_draft(), "a");
        press(&ui, "b");
        press(&ui, "\u{f702}"); // Left must still move the ordinary compose caret.
        press(&ui, "x");
        press(&ui, "\n"); // Ordinary Return inserts a newline rather than opening or marking.
        assert_eq!(ui.get_draft(), "ax\nb");
        assert_eq!(opened.borrow().len(), 2);
        assert_eq!(marked.borrow().len(), 1);
        assert_eq!(marked_unread.borrow().as_slice(), ["row-0"]);
        ui.hide().unwrap();
    }
}

#[cfg(test)]
mod access_test;

#[cfg(test)]
mod filter_test;
