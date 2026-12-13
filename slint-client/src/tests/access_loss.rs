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
        direct: false,
    }
}

#[test]
fn revoked_active_room_disappears_before_a_pending_navigation_finishes() {
    i_slint_backend_testing::init_no_event_loop();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    for with_other in [true, false] {
        let ui = Postroom::new().unwrap();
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
        next.selection.team = "team".into();
        if with_other {
            let other = RoomLine {
                id: "other".into(),
                name: "Other channel".into(),
                ..private_room()
            };
            original.rooms.push(other.clone());
            next.channel = other.name.clone();
            next.selection.room(Some(other.id.clone()));
            next.rooms.push(other);
            next.draft.text = "unselected draft".into();
        }
        show(original.clone());
        let preview = ui.global::<MediaPreview>();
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
        {
            let held = state.lock().unwrap();
            assert!(held.view.selection.room.is_none());
            assert!(media::visible_file(&held.view, "private-file").is_none());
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
