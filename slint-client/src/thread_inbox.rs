use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use mm_client::{Client, FollowedPage};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use tokio::runtime::Handle;

use crate::{FollowedRow, Postroom, ThreadInbox};

type Session = Box<dyn Fn() -> Option<(Client, u64)>>;

pub struct Inbox {
    window: slint::Weak<Postroom>,
    runtime: Handle,
    session: Session,
    open: Box<dyn Fn(String)>,
    model: Rc<VecModel<FollowedRow>>,
    team: RefCell<String>,
    cursor: RefCell<Option<String>>,
    list_revision: Cell<u64>,
    follow_revision: Cell<u64>,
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
        team: RefCell::default(),
        cursor: RefCell::default(),
        list_revision: Cell::default(),
        follow_revision: Cell::default(),
    });
    let global = window.global::<ThreadInbox>();
    global.set_rows(ModelRc::from(inbox.model.clone()));
    let work = inbox.clone();
    global.on_show(move |team| work.show(team.into()));
    let work = inbox.clone();
    global.on_close(move || work.close());
    let work = inbox.clone();
    global.on_open(move |id| {
        if (0..work.model.row_count())
            .any(|i| work.model.row_data(i).is_some_and(|row| row.id == id))
        {
            work.close();
            (work.open)(id.into());
        }
    });
    let work = inbox.clone();
    global.on_load_more(move || work.fetch(true));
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

impl Inbox {
    fn advance(revision: &Cell<u64>) -> u64 {
        let next = revision.get().wrapping_add(1);
        revision.set(next);
        next
    }

    pub fn close(&self) {
        Self::advance(&self.list_revision);
        self.model.set_vec(Vec::new());
        self.cursor.replace(None);
        if let Some(window) = self.window.upgrade() {
            let global = window.global::<ThreadInbox>();
            global.set_visible(false);
            global.set_error_text("".into());
            global.set_more(false);
            global.set_busy(false);
        }
    }

    pub fn reset(&self) {
        self.close();
        Self::advance(&self.follow_revision);
        if let Some(window) = self.window.upgrade() {
            window.global::<ThreadInbox>().set_follow_state("".into());
        }
    }

    pub fn invalidate_membership(self: &Rc<Self>) {
        if self
            .window
            .upgrade()
            .is_some_and(|w| w.global::<ThreadInbox>().get_visible())
        {
            let team = self.team.borrow().clone();
            self.show(team);
        }
    }

    fn show(self: &Rc<Self>, team: String) {
        if team.is_empty() || (self.session)().is_none() {
            return;
        }
        let Some(window) = self.window.upgrade() else {
            return;
        };
        self.model.set_vec(Vec::new());
        self.team.replace(team);
        self.cursor.replace(None);
        let global = window.global::<ThreadInbox>();
        global.set_visible(true);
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
        if !global.get_visible() || (more && global.get_busy()) {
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
        let task = self
            .runtime
            .spawn(async move { client.followed_threads(&team, before.as_deref()).await });
        let work = self.clone();
        let _ = slint::spawn_local(async move {
            let result = task.await;
            if work.list_revision.get() != revision
                || (work.session)().map(|(_, e)| e) != Some(epoch)
            {
                return;
            }
            let Some(window) = work.window.upgrade() else {
                return;
            };
            let global = window.global::<ThreadInbox>();
            global.set_busy(false);
            match result {
                Ok(Ok(page)) => work.install(page),
                Ok(Err(error)) => global.set_error_text(error.to_string().into()),
                Err(_) => global.set_error_text("Could not load followed threads.".into()),
            }
        });
    }

    fn install(&self, page: FollowedPage) {
        self.cursor.replace(page.older_than);
        for thread in page.threads {
            if (0..self.model.row_count()).any(|i| {
                self.model
                    .row_data(i)
                    .is_some_and(|r| r.id.as_str() == thread.root.id)
            }) {
                continue;
            }
            let unread = unread_label(thread.unread_replies, thread.unread_mentions);
            let snippet: String = thread.root.body.chars().take(180).collect();
            self.model.push(FollowedRow {
                id: thread.root.id.into(),
                author: thread.root.author.into(),
                room: thread.room_name.into(),
                body: if snippet.is_empty() {
                    "Thread without text".into()
                } else {
                    snippet.into()
                },
                unread: unread.into(),
            });
        }
        if let Some(window) = self.window.upgrade() {
            window
                .global::<ThreadInbox>()
                .set_more(self.cursor.borrow().is_some());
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

fn unread_label(replies: u32, mentions: u32) -> String {
    match (replies, mentions) {
        (0, 0) => String::new(),
        (1, 0) => "1 unread reply".into(),
        (_, 0) => format!("{replies} unread replies"),
        (_, 1) => format!("{replies} unread · 1 mention"),
        _ => format!("{replies} unread · {mentions} mentions"),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn unread_labels_preserve_both_server_counters() {
        assert_eq!(super::unread_label(0, 0), "");
        assert_eq!(super::unread_label(1, 0), "1 unread reply");
        assert_eq!(super::unread_label(5, 0), "5 unread replies");
        assert_eq!(super::unread_label(4, 1), "4 unread · 1 mention");
        assert_eq!(super::unread_label(8, 2), "8 unread · 2 mentions");
    }
}
