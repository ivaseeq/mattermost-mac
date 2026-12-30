use super::*;
use crate::controller::RoomLine;
use mm_client::FileInfo;

fn private_room() -> RoomLine {
    RoomLine {
        id: "secret".into(),
        name: "Private channel".into(),
        detail: String::new(),
        unread: 1,
        mentions: 0,
        last_post_at: 0,
        direct: false,
    }
}

#[test]
fn revoked_active_room_disappears_before_a_pending_navigation_finishes() {
    i_slint_backend_testing::init_no_event_loop();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    for (with_other, lost_team) in [(true, false), (false, false), (true, true)] {
        let ui = Postroom::new().unwrap();
        rich_body::wire(&ui);
        ui.set_rooms(ModelRc::new(VecModel::<RoomRow>::default()));
        ui.on_filter_rooms(filter_rooms);
        ui.set_posts(ModelRc::new(VecModel::<PostRow>::default()));
        ui.set_replies(ModelRc::new(VecModel::<PostRow>::default()));
        let state = Ui::default();
        let navigation = Navigation::default();
        let visibility = Visibility::default();
        media::wire_preview(
            &ui,
            runtime.handle().clone(),
            state.clone(),
            ClientSlot::default(),
            navigation.clone(),
            tokio::sync::mpsc::unbounded_channel().0,
        );
        let show =
            |snapshot: Snapshot| render(&ui, &state, &navigation, &visibility, Arc::new(snapshot));

        let file = FileInfo {
            id: "private-file".into(),
            name: "private.png".into(),
            size: Some(4),
            mime_type: Some("image/png".into()),
        };
        let mut parent = post("parent");
        parent.body = "private message".into();
        parent.files.push(file.clone());
        let mut original = Snapshot {
            epoch: 1,
            signed_in: true,
            account: "member".into(),
            team: "Test".into(),
            channel: private_room().name,
            rooms: vec![private_room()],
            thread_parent: Some(parent.clone()),
            posts: vec![parent],
            replies: vec![post("private-reply")],
            draft_files: vec![file.clone()],
            reply_files: vec![file],
            ..Default::default()
        };
        original.teams = vec![
            ("team".into(), "Test".into()),
            ("second".into(), "Second".into()),
        ];
        original.selection.team = "team".into();
        original.selection.room(Some("secret".into()));
        original.selection.thread(Some("parent".into()));
        original.draft.text = "private draft".into();
        original.reply_draft.text = "private reply".into();
        let mut next = Snapshot {
            epoch: 1,
            signed_in: true,
            account: "member".into(),
            team: "Test".into(),
            membership_revision: 1,
            ..Default::default()
        };
        next.teams = original.teams.clone();
        next.selection.team = "team".into();
        if lost_team {
            next.teams.remove(0);
            next.selection.team = "second".into();
            next.team = "Second".into();
        }
        if with_other {
            let other = RoomLine {
                id: "other".into(),
                name: "Other channel".into(),
                ..private_room()
            };
            if !lost_team {
                original.rooms.push(other.clone());
            }
            next.channel = other.name.clone();
            next.selection.room(Some(other.id.clone()));
            next.rooms.push(other);
            next.draft.text = "unselected draft".into();
        }
        show(original.clone());
        let row = ui.get_posts().row_data(0).unwrap();
        let links = ui.global::<PostLinks>();
        let revision = || ui.global::<PostActions>().get_access_revision();
        assert!(links.invoke_copy_message_text(row.id.clone(), revision(), row.formatted.clone()));
        let preview = ui.global::<MediaPreview>();
        assert_eq!(
            media::owning_post(&state.lock().unwrap().view, "private-file").as_deref(),
            Some("parent")
        );
        preview.set_post("parent".into());
        preview.set_file("private-file".into());
        preview.set_name("private.png".into());
        preview.set_pixels(slint::Image::from_rgba8(slint::SharedPixelBuffer::new(
            1, 1,
        )));
        preview.set_state("ready".into());
        assert_eq!(ui.get_posts().row_data(0).unwrap().id, "parent");
        assert_eq!(ui.get_replies().row_data(0).unwrap().id, "private-reply");
        assert_eq!(ui.get_draft(), "private draft");
        assert_eq!(ui.get_reply_draft(), "private reply");
        assert_eq!(ui.get_draft_files().row_count(), 1);
        assert_eq!(ui.get_reply_files().row_count(), 1);
        let (_, destination, pending) = state
            .lock()
            .unwrap()
            .edit("newer draft".into(), false)
            .unwrap();

        // A notification advanced the intent, but its HTTP result hasn't
        // arrived. Access to the displayed private conversation was revoked.
        navigation.store(1, Ordering::Release);
        show(next.clone());
        assert!(ui.get_signed_in());
        // A menu opened after revocation uses the current revision.
        assert!(
            !links.invoke_copy_message_text(row.id, revision(), row.formatted),
            "could still copy after revocation, lost_team={lost_team}"
        );
        if lost_team {
            assert!(ui.get_teams().iter().all(|team| team.id != "team"));
            assert!(ui.get_rooms().row_count() == 0);
        }
        assert!(
            ui.get_selected_room().is_empty(),
            "selected {} during access loss",
            ui.get_selected_room()
        );
        assert!(ui.get_thread_root().is_empty() && ui.get_thread_parent().id.is_empty());
        assert!(ui.get_channel_name().is_empty());
        assert!(ui.get_rooms().iter().all(|row| row.id != "secret"));
        assert_eq!(ui.get_posts().row_count() + ui.get_replies().row_count(), 0);
        assert!(ui.get_draft().is_empty() && ui.get_reply_draft().is_empty());
        assert_eq!(
            ui.get_draft_files().row_count() + ui.get_reply_files().row_count(),
            0
        );
        assert!(preview.get_file().is_empty() && preview.get_name().is_empty());
        assert_eq!(preview.get_pixels().size().width, 0);
        assert!(preview.get_state().is_empty());
        assert!(preview.get_post().is_empty() && !preview.get_can_save());
        {
            let held = state.lock().unwrap();
            assert!(held.view.selection.room.is_none());
            assert!(media::owning_post(&held.view, "private-file").is_none());
            assert_eq!(held.pending.get(&destination), Some(&pending));
        }

        next.intent = 1;
        if with_other {
            next.posts = vec![post("other post")];
        }
        show(next);
        assert_eq!(ui.get_posts().row_count(), usize::from(with_other));
        if with_other {
            assert_eq!(ui.get_selected_room(), "other");
            assert_eq!(ui.get_draft(), "unselected draft");
        }
        show(Snapshot {
            signed_in: true,
            epoch: 2,
            intent: 1,
            account: "second".into(),
            ..Default::default()
        });
        original.intent = 1;
        show(original);
        assert_eq!(ui.get_account_label(), "second");
        assert!(ui.get_draft().is_empty() && ui.get_selected_room().is_empty());
        assert!(state.lock().unwrap().pending.is_empty());
    }
}

#[test]
fn revoking_another_room_during_navigation_hides_its_name_and_preserves_the_active_draft() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = Postroom::new().unwrap();
    ui.set_rooms(ModelRc::new(VecModel::<RoomRow>::default()));
    ui.on_filter_rooms(filter_rooms);
    ui.set_posts(ModelRc::new(VecModel::<PostRow>::default()));
    let state = Ui::default();
    let navigation = Navigation::default();
    let visibility = Visibility::default();
    let show =
        |snapshot: Snapshot| render(&ui, &state, &navigation, &visibility, Arc::new(snapshot));
    let active = RoomLine {
        id: "joined".into(),
        name: "Current".into(),
        ..private_room()
    };
    let mut before = Snapshot {
        epoch: 4,
        signed_in: true,
        channel: active.name.clone(),
        rooms: vec![active.clone(), private_room()],
        favorites: vec!["secret".into()],
        posts: vec![post("visible")],
        ..Default::default()
    };
    before.selection.team = "home".into();
    before.selection.room(Some("joined".into()));
    before.draft.text = "my draft".into();
    show(before.clone());
    assert_eq!(ui.get_rooms().row_count(), 2);
    navigation.store(1, Ordering::Release);
    let mut revoked = before.clone();
    revoked.membership_revision += 1;
    revoked.rooms = vec![active];
    revoked.favorites.clear();
    revoked.draft.text = "other view".into();
    revoked.posts.clear();
    show(revoked);
    assert_eq!(ui.get_rooms().row_count(), 1);
    assert_eq!(ui.get_rooms().row_data(0).unwrap().id, "joined");
    assert_eq!(ui.get_selected_room(), "joined");
    assert_eq!(ui.get_posts().row_data(0).unwrap().id, "visible");
    assert_eq!(ui.get_draft(), "my draft");
    before.intent = 1;
    show(before);
    assert_eq!(ui.get_rooms().row_count(), 1);
    let held = state.lock().unwrap();
    assert!(held.view.favorites.is_empty());
    assert_eq!(held.view.rooms.len(), 1);
}

#[test]
fn sequential_revocations_do_not_adopt_a_superseded_teams_directory() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = Postroom::new().unwrap();
    ui.set_rooms(ModelRc::new(VecModel::<RoomRow>::default()));
    ui.on_filter_rooms(filter_rooms);
    ui.set_posts(ModelRc::new(VecModel::<PostRow>::default()));
    let state = Ui::default();
    let navigation = Navigation::default();
    let visibility = Visibility::default();
    let show = |view: Snapshot| render(&ui, &state, &navigation, &visibility, Arc::new(view));
    let room = |id: &str| RoomLine {
        id: id.into(),
        name: id.into(),
        ..private_room()
    };
    let mut shown = Snapshot {
        signed_in: true,
        rooms: ["x", "a", "y"].into_iter().map(room).collect(),
        favorites: vec!["x".into(), "y".into()],
        teams: vec![("one".into(), "One".into()), ("two".into(), "Two".into())],
        team: "One".into(),
        channel: "a".into(),
        posts: vec![post("private")],
        epoch: 7,
        ..Default::default()
    };
    shown.selection.team = "one".into();
    shown.selection.room(Some("a".into()));
    shown.draft.text = "keep until a is revoked".into();
    for cross_team in [true, false] {
        shown.epoch += 1;
        navigation.store(0, Ordering::Release);
        show(shown.clone());
        navigation.store(2, Ordering::Release);
        let mut incoming = shown.clone();
        incoming.intent = 1;
        incoming.draft.text = "unrequested".into();
        incoming.posts = vec![post("new-post")];
        incoming.rooms.push(room("new"));
        incoming.selection.room(Some("new".into()));
        if cross_team {
            incoming.selection.team = "two".into();
            incoming.team = "Two".into();
            incoming.rooms = vec![room("new")];
        }
        for (index, id) in ["x", "a", "y"].into_iter().enumerate() {
            incoming.membership_revision += 1;
            if cross_team {
                Arc::make_mut(&mut incoming.denied_rooms).insert(id.into(), "two".into());
            } else {
                incoming.rooms.retain(|row| row.id != id);
            }
            show(incoming.clone());
            assert_eq!(ui.get_selected_team(), "one");
            assert_eq!(ui.get_rooms().row_count(), 2 - index);
            assert!(
                ui.get_rooms()
                    .iter()
                    .all(|row| row.id != id && row.id != "new")
            );
            if index == 0 {
                assert_eq!(ui.get_selected_room(), "a");
                assert_eq!(ui.get_draft(), "keep until a is revoked");
                assert_eq!(ui.get_posts().row_data(0).unwrap().id, "private");
            } else {
                assert!(ui.get_selected_room().is_empty());
                assert!(ui.get_draft().is_empty());
                assert_eq!(ui.get_posts().row_count(), 0);
            }
        }
        // Even a matching intent may carry an older set of access rights.
        let mut late = shown.clone();
        late.intent = 2;
        show(late);
        assert_eq!(ui.get_rooms().row_count(), 0);
        assert!(state.lock().unwrap().view.favorites.is_empty());
        incoming.intent = 2;
        show(incoming);
        assert_eq!(ui.get_selected_room(), "new");
        assert_eq!(ui.get_draft(), "unrequested");
        assert_eq!(ui.get_posts().row_data(0).unwrap().id, "new-post");
    }
}

#[test]
fn channel_info_does_not_outlive_a_live_disconnect_during_navigation() {
    use crate::controller::channel_directory::{ChannelInfo, Page, Panel};
    i_slint_backend_testing::init_no_event_loop();
    let ui = Postroom::new().unwrap();
    ui.set_rooms(ModelRc::new(VecModel::<RoomRow>::default()));
    ui.on_filter_rooms(filter_rooms);
    let state = Ui::default();
    let navigation = Navigation::default();
    let visibility = Visibility::default();
    let show = |snapshot| render(&ui, &state, &navigation, &visibility, Arc::new(snapshot));
    let mut original = Snapshot {
        epoch: 1,
        signed_in: true,
        post_access_online: true,
        account: "member".into(),
        team: "Test".into(),
        channel: private_room().name,
        rooms: vec![private_room()],
        channel_panel: Panel {
            page: Page::Info,
            info: Some(ChannelInfo {
                name: "Private channel".into(),
                header: "Private header".into(),
                purpose: "Private purpose".into(),
                visibility: mm_client::ChannelVisibility::Private,
                muted: None,
            }),
            ..Default::default()
        },
        ..Default::default()
    };
    original.selection.team = "team".into();
    original.selection.room(Some("secret".into()));
    original.draft.text = "still editing".into();
    show(original.clone());
    let directory = ui.global::<ChannelDirectory>();
    assert_eq!(directory.get_page(), "info");
    assert_eq!(directory.get_info().purpose, "Private purpose");
    navigation.store(1, Ordering::Release);
    let mut offline = original.clone();
    offline.post_access_online = false;
    offline.membership_revision += 1;
    offline.channel_panel = Panel::default();
    show(offline.clone());
    assert_eq!(directory.get_page(), "");
    assert!(directory.get_info().purpose.is_empty());
    assert!(directory.get_info().header.is_empty());
    assert_eq!(state.lock().unwrap().view.draft.text, "still editing");
    // A late snapshot must not restore the metadata.
    show(original.clone());
    assert_eq!(directory.get_page(), "");
    offline.intent = 1;
    show(offline);
    original.intent = 1;
    original.membership_revision = 2;
    show(original);
    assert_eq!(directory.get_page(), "info");
    assert_eq!(directory.get_info().purpose, "Private purpose");
}
