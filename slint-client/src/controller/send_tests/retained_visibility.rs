use super::*;
use crate::{
    Postroom, ReaderRoute, ReaderTarget, RetainedDrafts, wire_retained_draft_read_visibility,
};
use slint::{ComponentHandle, PhysicalSize};

#[tokio::test]
async fn opening_restore_suppresses_a_queued_channel_receipt_without_a_tick() {
    i_slint_backend_testing::init_no_event_loop();
    for reply in [false, true] {
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}/", server.local_addr().unwrap());
        let fixture = tokio::spawn(async move {
            let (mut stream, _) = server.accept().await.unwrap();
            let (line, _) = request(&mut stream).await;
            assert!(line.starts_with("GET /api/v4/users/me "));
            json_reply(stream, json!({"id": USER, "username": "fixture"})).await;

            let (mut stream, _) = server.accept().await.unwrap();
            let (line, body) = request(&mut stream).await;
            assert!(line.starts_with("POST /api/v4/channels/members/me/view "));
            assert_eq!(
                serde_json::from_str::<Value>(&body).unwrap()["channel_id"],
                ROOM
            );
            json_reply(stream, json!({"status": "OK"})).await;
        });
        let ports = runtime::ForegroundPorts::default();
        let mut controller = Controller {
            client: Some(Client::resume(&address, "fixture-token").await.unwrap()),
            visibility: ports.visibility.clone(),
            ..Controller::default()
        };
        controller.workspace.select_room(Some(ROOM.into()));
        if reply {
            controller.workspace.selection.root = Some("thread".into());
        }
        controller.view_ready = Some(controller.workspace.selection.clone());
        controller.workspace.posts = vec![tests::history_post("tail", 1, ROOM)];
        let selection = controller.workspace.selection.clone();
        let sample = |now| {
            *ports.visibility.lock().unwrap() = Some(VisibleRoom {
                epoch: 0,
                intent: 0,
                selection: selection.clone(),
                latest_post: "tail".into(),
                since: now - READ_DWELL,
                sampled: now,
            });
        };

        let ui = Postroom::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1180, 790));
        ui.set_signed_in(true);
        ui.set_selected_room(ROOM.into());
        if reply {
            ui.set_thread_root("thread".into());
        }
        ui.show().unwrap();
        let route = ReaderRoute::default();
        route.bind(Some(ReaderTarget::new(&Default::default(), &ports, || {
            true
        })));
        wire_retained_draft_read_visibility(&ui, &route);
        ui.global::<RetainedDrafts>()
            .on_review(move |requested| requested == reply);

        let now = Instant::now();
        sample(now);
        ui.invoke_review_retained_draft(!reply);
        assert!(!ui.get_retained_draft_open());
        assert!(ports.visibility.lock().unwrap().is_some());
        controller.maybe_mark_read(now);
        assert!(controller.receipt_job.is_some());

        // The current-thread runtime has not polled the queued receipt yet.
        ui.invoke_review_retained_draft(reply);
        assert!(ui.get_retained_draft_open());
        assert!(!ui.get_channel_readable());
        assert!(!ui.get_notification_thread_readable());
        assert!(ports.visibility.lock().unwrap().is_none());
        let job = timeout(WAIT, controller.jobs.join_next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(
            &job,
            Job::Read(
                _,
                _,
                Err(Error::InvalidInput(
                    "The conversation is no longer visible."
                ))
            )
        ));
        controller.complete(job);

        ui.invoke_close_retained_draft();
        assert!(ports.visibility.lock().unwrap().is_none());
        let now = Instant::now();
        sample(now);
        controller.maybe_mark_read(now);
        finish(&mut controller).await;
        timeout(WAIT, fixture).await.unwrap().unwrap();
        ui.hide().unwrap();
    }
}
