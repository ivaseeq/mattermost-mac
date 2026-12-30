use super::*;

fn page(entries: &[(&str, u32, u32)], cursor: Option<&str>) -> FollowedPage {
    FollowedPage {
        threads: entries
            .iter()
            .map(
                |&(id, unread_replies, unread_mentions)| mm_client::FollowedThread {
                    root: mm_client::Post {
                        id: id.into(),
                        channel_id: "room".into(),
                        root_id: String::new(),
                        user_id: "author".into(),
                        author: "Author".into(),
                        body: id.into(),
                        created_at: 1,
                        edited_at: 0,
                        pinned: false,
                        system: false,
                        reply_count: 1,
                        pending_id: String::new(),
                        files: vec![],
                        reactions: vec![],
                    },
                    room_name: "Room".into(),
                    unread_replies,
                    unread_mentions,
                    last_reply_at: 100,
                },
            )
            .collect(),
        older_than: cursor.map(str::to_owned),
    }
}

#[test]
fn filters_share_pagination_and_only_open_visible_roots() {
    i_slint_backend_testing::init_no_event_loop();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let ui = Postroom::new().unwrap();
    ui.set_selected_team("team".into());
    let opened = Rc::new(RefCell::new(Vec::new()));
    let observed = opened.clone();
    let inbox = wire(
        &ui,
        runtime.handle().clone(),
        || None,
        move |root| {
            observed.borrow_mut().push(root);
        },
    );
    inbox.team.replace("team".into());
    let panel = ui.global::<ThreadInbox>();
    panel.set_visible(true);

    inbox.install(
        page(&[("read", 0, 0), ("reply-only", 1, 0)], Some("cursor")),
        false,
    );
    panel.invoke_set_filter("mentions".into());
    assert_eq!(panel.get_rows().row_count(), 0);
    assert!(panel.get_more());
    assert_eq!(inbox.cursor.borrow().as_deref(), Some("cursor"));

    // A pending page was requested under the original mode. Its rows
    // populate the shared list and are projected through the current filter.
    inbox.finish_fetch(
        inbox.list_revision.get(),
        true,
        Ok(Ok(page(&[("mention-only", 0, 1), ("both", 2, 1)], None))),
    );
    assert_eq!(panel.get_rows().row_count(), 2);
    assert!(!panel.get_more());
    assert_eq!(panel.invoke_adjacent_unread(-1, 1), 0);
    assert_eq!(panel.invoke_adjacent_unread(0, 1), 1);
    assert_eq!(panel.invoke_adjacent_unread(1, 1), -1);
    panel.invoke_open("reply-only".into());
    assert!(opened.borrow().is_empty());
    let row = panel.get_rows().row_data(0).unwrap();
    panel.invoke_open(row.id);
    assert_eq!(opened.borrow().as_slice(), ["mention-only"]);
    assert!(inbox.receipt_job.borrow().is_none());
    assert_eq!(panel.get_filter_key(), "all");
}

#[test]
fn receipt_changes_filter_membership_and_retires_focus_by_root() {
    i_slint_backend_testing::init_no_event_loop();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let ui = Postroom::new().unwrap();
    ui.set_selected_team("team".into());
    let inbox = wire(&ui, runtime.handle().clone(), || None, |_| {});
    inbox.team.replace("team".into());
    let panel = ui.global::<ThreadInbox>();
    panel.set_visible(true);
    inbox.install(
        page(&[("read", 0, 0), ("target", 0, 1), ("next", 1, 0)], None),
        false,
    );
    panel.invoke_set_filter("unread".into());

    panel.set_receipt_focus("target".into());
    let revision = panel.get_focus_revision();
    let partial = mm_client::ThreadReadState {
        unread_replies: 1,
        unread_mentions: 0,
        last_reply_at: 120,
    };
    inbox.preserve_receipt_focus("target", || {
        inbox.apply_receipt("target", Receipt::Read(100), &partial);
    });
    assert_eq!(panel.get_focus_revision(), revision);
    assert_eq!(panel.get_rows().row_data(0).unwrap().id, "target");
    assert_eq!(inbox.cutoffs.borrow().get("target"), Some(&100));

    // The final acknowledgement removes target from the projection.
    panel.set_receipt_focus("target".into());
    let read = mm_client::ThreadReadState {
        unread_replies: 0,
        unread_mentions: 0,
        last_reply_at: 100,
    };
    inbox.preserve_receipt_focus("target", || {
        inbox.apply_receipt("target", Receipt::Read(100), &read)
    });
    assert_ne!(panel.get_focus_revision(), revision);
    assert_eq!(panel.get_focus_index(), 0);
    assert_eq!(panel.get_rows().row_data(0).unwrap().id, "next");
    assert!(row_index(inbox.model.as_ref(), "target").is_some());

    panel.set_receipt_focus("next".into());
    inbox.preserve_receipt_focus("next", || {
        inbox.apply_receipt("next", Receipt::Read(100), &read)
    });
    assert_eq!(panel.get_rows().row_count(), 0);
    assert_eq!(panel.get_focus_index(), -1);

    // A reset (used by access/account changes) clears both projections and
    // fences a late successful page even if the panel is visible again.
    let stale_revision = inbox.list_revision.get();
    inbox.retire_list();
    panel.set_visible(true);
    inbox.finish_fetch(stale_revision, true, Ok(Ok(page(&[("old", 0, 1)], None))));
    assert_eq!(panel.get_filter_key(), "all");
    assert_eq!(panel.get_rows().row_count(), 0);
    assert_eq!(inbox.model.row_count(), 0);
    assert!(inbox.cutoffs.borrow().is_empty());
}

#[test]
fn mention_only_threads_are_both_unread_and_mentions() {
    let counts = [(0, 0), (2, 0), (0, 1), (1, 3)];
    let matches = |filter: InboxFilter| {
        counts
            .into_iter()
            .map(|(r, m)| filter.includes(r, m))
            .collect::<Vec<_>>()
    };
    assert_eq!(matches(InboxFilter::All), [true; 4]);
    assert_eq!(matches(InboxFilter::Unread), [false, true, true, true]);
    assert_eq!(matches(InboxFilter::Mentions), [false, false, true, true]);
    assert!(InboxFilter::from_key("other").is_none());
}

#[test]
fn moved_focus_stays_at_the_old_position_or_returns_to_the_filter() {
    assert_eq!(replacement_index(1, 3), Some(1));
    assert_eq!(replacement_index(2, 2), Some(1));
    assert_eq!(replacement_index(0, 0), None);
}
