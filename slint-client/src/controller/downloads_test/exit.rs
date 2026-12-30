use super::*;

#[tokio::test]
async fn exit_returns_with_disk_cleanup_still_held() {
    timeout(Duration::from_secs(5), async {
        let directory = tempfile::tempdir().unwrap();
        let selected = directory.path().join("chosen.txt");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut ctrl, body) = start_download(&listener, &selected).await;
        let stalled = ctrl.downloads.track_cleanup();

        ctrl.stop_jobs_for_exit().await;
        assert!(ctrl.jobs.is_empty());
        assert!(
            stalled.is_closed(),
            "shutdown still holds the cleanup receiver"
        );
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
        drop((stalled, body));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn exit_cleans_a_save_while_the_server_holds_the_body() {
    timeout(Duration::from_secs(5), async {
        let directory = tempfile::tempdir().unwrap();
        let selected = directory.path().join("chosen.txt");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut ctrl, body) = start_download(&listener, &selected).await;
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);

        ctrl.stop_jobs_for_exit().await;
        assert!(ctrl.jobs.is_empty());
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
        drop(body);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn exit_cleans_a_save_while_the_server_holds_post_info_after_eof() {
    timeout(Duration::from_secs(5), async {
        let directory = tempfile::tempdir().unwrap();
        let selected = directory.path().join("chosen.txt");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut ctrl, body) = start_download(&listener, &selected).await;
        finish_body(body).await;
        complete_download(&mut ctrl).await;
        file_owner(&listener, "attachment", "source").await;
        let proof = retrieve(&listener, "/api/v4/posts/source/info").await;
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
        let (finish_logout, logout_held) = tokio::sync::oneshot::channel();
        ctrl.logout = Some(tokio::spawn(async move { logout_held.await.is_ok() }));

        ctrl.stop_jobs_for_exit().await;
        assert!(ctrl.jobs.is_empty());
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
        finish_logout.send(()).unwrap();
        assert!(ctrl.logout.take().unwrap().await.unwrap());
        drop(proof);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn exit_drops_an_already_ready_save_without_publishing_it() {
    timeout(Duration::from_secs(5), async {
        let directory = tempfile::tempdir().unwrap();
        let selected = directory.path().join("chosen.txt");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut ctrl, body) = start_download(&listener, &selected).await;
        finish_body(body).await;
        complete_download(&mut ctrl).await;
        file_owner(&listener, "attachment", "source").await;
        post_location(&listener, "source", true).await;

        // Put the real, checked completion back in the queue. Keep a handle
        // to establish that it is ready before the shutdown turn.
        let checked = ctrl.jobs.join_next().await.unwrap().unwrap();
        assert!(matches!(&checked, Job::Download(..)));
        let ready = ctrl.jobs.spawn(async move { checked });
        while !ready.is_finished() {
            tokio::task::yield_now().await;
        }
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
        assert!(!selected.exists());

        ctrl.stop_jobs_for_exit().await;
        assert!(ctrl.jobs.is_empty());
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    })
    .await
    .unwrap();
}
