use super::{WAIT, dispatcher, handle};
use crate::{
    account_dispatch::*,
    draft_io::DraftWriter,
    workspace::{Destination, Draft},
};
use local_state::LocalState;
use tokio::time::{Duration, sleep, timeout};

#[tokio::test]
async fn accepted_discard_revokes_a_while_background_b_is_stopping() {
    let profile = tempfile::tempdir().unwrap();
    let server = "https://a.fixture.invalid";
    let open = || LocalState::open_at(profile.path(), server, "same-user").unwrap();
    open().set_draft("room", None, "already saved").unwrap();
    let mut dispatcher = dispatcher();
    let writer = Arc::new(
        dispatcher
            .draft_publication
            .sync_scope(|| DraftWriter::start(open(), || {}).unwrap()),
    );
    let release_a = writer.pause();
    assert!(writer.edit(
        Destination {
            room: "room".into(),
            root: None
        },
        Draft {
            edit: 1,
            text: "unwritten A edit".into()
        },
    ));

    let a = dispatcher
        .runtime
        .reserve(AccountKey::new(server, "same-user"), Some(handle(1)))
        .unwrap();
    let (a_sender, mut a_receiver) = mpsc::unbounded_channel();
    dispatcher.runtime.install(&a, a_sender).unwrap();
    let a_writer = writer.clone();
    let a_task = tokio::spawn(async move {
        while let Some(command) = a_receiver.recv().await {
            match command {
                WorkerCommand::Activate(_, _, reply) => reply.send(true).unwrap(),
                WorkerCommand::Stop(ExitMode::DiscardUnwritten, reply) => {
                    let stopped = Arc::try_unwrap(a_writer)
                        .ok()
                        .unwrap()
                        .finish(ExitMode::DiscardUnwritten);
                    reply.send(stopped).unwrap();
                    return WorkerExit::Stopped(stopped);
                }
                _ => panic!("unexpected command to A"),
            }
        }
        panic!("A stopped without a reply");
    });
    dispatcher
        .tasks
        .push((a.clone(), WorkerTask::Running(a_task)));

    let b = dispatcher
        .runtime
        .reserve(
            AccountKey::new("https://b.fixture.invalid", "same-user"),
            Some(handle(2)),
        )
        .unwrap();
    let (b_sender, mut b_receiver) = mpsc::unbounded_channel();
    dispatcher.runtime.install(&b, b_sender).unwrap();
    let (b_stopping, b_waiting) = oneshot::channel();
    let (release_b, b_gate) = oneshot::channel();
    let b_task = tokio::spawn(async move {
        let Some(WorkerCommand::Stop(ExitMode::DiscardUnwritten, reply)) = b_receiver.recv().await
        else {
            panic!("expected Discard for B");
        };
        b_stopping.send(()).unwrap();
        b_gate.await.unwrap();
        reply.send(true).unwrap();
        WorkerExit::Stopped(true)
    });
    dispatcher.tasks.push((b, WorkerTask::Running(b_task)));
    dispatcher
        .handoff(&a, handle(1), SwitchTicket::default(), || Ok(Some(())))
        .await
        .unwrap();
    let activation = dispatcher.foreground.as_ref().unwrap().activation.clone();
    let (input, requests) = mpsc::unbounded_channel();
    let (_events, publications) = mpsc::unbounded_channel();
    let dispatch = Handle {
        input,
        latest: Default::default(),
        route: dispatcher.route.clone(),
    };
    let run = tokio::spawn(dispatcher.run(requests, publications, |_, _, _| async {
        panic!("Discard must not start an account")
    }));
    let scope = dispatch.exit_scope(Some(&activation)).unwrap();
    let stop = tokio::spawn(async move {
        dispatch
            .stop_scoped_outcome(scope, ExitMode::DiscardUnwritten)
            .await
    });
    timeout(WAIT, b_waiting).await.unwrap().unwrap();
    assert!(!stop.is_finished());
    let _ = release_a.send(());
    timeout(WAIT, async {
        while !writer.is_finished() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("A's writer could still publish while B held Discard");
    assert!(!stop.is_finished());
    assert_eq!(open().try_draft("room", None).unwrap(), "already saved");
    drop(writer);
    release_b.send(()).unwrap();
    assert_eq!(
        timeout(WAIT, stop).await.unwrap().unwrap(),
        StopOutcome::Stopped
    );
    assert!(timeout(WAIT, run).await.unwrap().unwrap().is_none());
    assert_eq!(open().try_draft("room", None).unwrap(), "already saved");
}
