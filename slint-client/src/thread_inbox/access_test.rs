use super::*;
use crate::{ADDONS, Addons, Navigation, Ui, Visibility, controller::Snapshot, render};
use std::sync::atomic::Ordering;

fn private_page() -> FollowedPage {
    FollowedPage {
        threads: vec![mm_client::FollowedThread {
            root: mm_client::Post {
                id: "root".into(),
                channel_id: "private".into(),
                root_id: String::new(),
                user_id: "member".into(),
                author: "Author".into(),
                body: "Private snippet".into(),
                created_at: 1,
                edited_at: 0,
                pinned: false,
                system: false,
                reply_count: 1,
                pending_id: String::new(),
                files: vec![],
                reactions: vec![],
            },
            room_name: "Private room".into(),
            unread_replies: 1,
            unread_mentions: 0,
            last_reply_at: 5,
        }],
        older_than: Some("cursor".into()),
    }
}

#[test]
fn membership_fences_followed_threads_before_navigation_finishes() {
    i_slint_backend_testing::init_no_event_loop();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let ui = Postroom::new().unwrap();
    let state = Ui::default();
    let navigation = Navigation::default();
    let visibility = Visibility::default();
    let handle = runtime.handle();
    let inbox = wire(
        &ui,
        handle.clone(),
        || None,
        |_| panic!("opened stale thread"),
    );
    ADDONS.with(|slot| {
        slot.replace(Some(Addons {
            actions: crate::post_actions::wire_actions(
                &ui,
                handle.clone(),
                || None,
                |_| {},
                |_, _| {},
                |_, _| {},
            ),
            reactions: crate::reactions::wire_reactions(&ui, handle.clone(), || None),
            threads: inbox.clone(),
        }))
    });
    let mut snapshot = Snapshot {
        signed_in: true,
        ..Default::default()
    };
    snapshot.selection.room(Some("public".into()));
    render(
        &ui,
        &state,
        &navigation,
        &visibility,
        snapshot.clone().into(),
    );
    let panel = ui.global::<ThreadInbox>();

    // A notification has advanced navigation while OpenOriginal is pending.
    // A live membership revision may precede the refreshed room directory.
    for intent in [0, 1] {
        navigation.store(1, Ordering::Release);
        panel.set_visible(true);
        inbox.install(private_page(), false);
        let held = Inbox::advance(&inbox.list_revision);
        assert_eq!(
            panel.get_rows().row_data(0).unwrap().body,
            "Private snippet"
        );
        snapshot.membership_revision += 1;
        snapshot.intent = intent;
        render(
            &ui,
            &state,
            &navigation,
            &visibility,
            snapshot.clone().into(),
        );
        assert_eq!(
            panel.get_rows().row_count(),
            0,
            "private row after revocation at intent {intent}"
        );
        assert!(inbox.cutoffs.borrow().is_empty());
        assert!(!panel.get_more());
        // A successful reply belonging to the previous list must stay fenced
        // even if a new panel is visible before the reply reaches the UI.
        panel.set_visible(true);
        inbox.finish_fetch(held, true, Ok(Ok(private_page())));
        assert_eq!(panel.get_rows().row_count(), 0);
        panel.invoke_open("root".into());
        assert_eq!(
            state.lock().unwrap().view.selection.room.as_deref(),
            Some("public")
        );
    }
    // Ordinary dismissal lets a receipt finish, but a later revocation
    // during another pending navigation must cancel even that hidden job.
    panel.invoke_close();
    let task = runtime.spawn(std::future::pending::<()>());
    inbox.receipt_job.replace(Some(PendingReceipt {
        epoch: snapshot.epoch,
        team: snapshot.selection.team.clone(),
        root: "root".into(),
        abort: task.abort_handle(),
    }));
    navigation.store(2, Ordering::Release);
    snapshot.membership_revision += 1;
    render(&ui, &state, &navigation, &visibility, snapshot.into());
    assert!(
        inbox.receipt_job.borrow().is_none(),
        "a hidden receipt survived access loss"
    );
    assert!(runtime.block_on(task).unwrap_err().is_cancelled());
    ADDONS.with(|slot| slot.take());
}
