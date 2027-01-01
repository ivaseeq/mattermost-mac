use super::*;
#[path = "discard_publication_test.rs"]
mod discard_publication_test;
#[path = "expired_worker_tests.rs"]
pub(crate) mod expired_worker_tests;
#[path = "../shutdown/add_rollback.rs"]
mod shutdown_add_rollback;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    time::{Duration, timeout},
};

const WAIT: Duration = Duration::from_secs(2);

fn handle(n: u8) -> SessionHandle {
    generation(n, 1)
}

fn generation(account: u8, generation: u8) -> SessionHandle {
    serde_json::from_value(serde_json::json!({
        "account": format!("{account:064x}"),
        "generation": format!("{generation:064x}"),
    }))
    .unwrap()
}

async fn verified_manual_login() -> (AttemptId, mm_client::Client) {
    use crate::controller::manual_auth::{ManualAuth, Outcome};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    let mut auth = ManualAuth::default();
    let (attempt, request) = auth.begin(None, server, "fixture".into(), "test-password".into());
    let reply = async {
        let (socket, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(socket);
        let mut first = String::new();
        reader.read_line(&mut first).await.unwrap();
        assert!(first.starts_with("POST /api/v4/users/login "));
        let mut length = 0;
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some((header, value)) = line.split_once(':')
                && header.eq_ignore_ascii_case("content-length")
            {
                length = value.trim().parse().unwrap();
            }
        }
        let mut request_body = vec![0; length];
        reader.read_exact(&mut request_body).await.unwrap();
        let body = r#"{"id":"same-user","username":"fixture"}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nToken: synthetic-token\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        reader
            .get_mut()
            .write_all(response.as_bytes())
            .await
            .unwrap();
    };
    let (completion, ()) = timeout(WAIT, async { tokio::join!(request.execute(), reply) })
        .await
        .unwrap();
    assert!(matches!(
        auth.complete(completion),
        Some((_, Outcome::Verified))
    ));
    let client = auth.take_verified(&attempt).unwrap();
    (attempt, client)
}

#[tokio::test]
async fn refused_reauth_and_cancelled_manual_sign_in_preserve_b() {
    let (b_attempt, client) = verified_manual_login().await;
    let mut dispatcher = dispatcher();
    let (b_detaching, detached) = oneshot::channel();
    let (_release, wait) = oneshot::channel();
    let b = install_for_key(
        &mut dispatcher,
        AccountKey::new(client.server(), client.me().id.as_str()),
        handle(2),
        Some((b_detaching, wait)),
        None,
    );
    dispatcher
        .handoff(&b, handle(2), SwitchTicket::default(), || Ok(Some(())))
        .await
        .unwrap();
    let visit = dispatcher.foreground.as_ref().unwrap().activation.clone();
    let (input, requests) = mpsc::unbounded_channel();
    let (_worker_events, publications) = mpsc::unbounded_channel();
    let router = Handle {
        input,
        latest: Default::default(),
        route: dispatcher.route.clone(),
    };
    let task = tokio::spawn(dispatcher.run(requests, publications, |_, _, _| async {
        panic!("a manual login started a saved-session switch")
    }));
    let mut reauth = router
        .begin_manual(b_attempt.clone(), Some(&visit), Some(handle(2)), 1)
        .unwrap();
    let result = router
        .submit_manual(&mut reauth, &b_attempt, client)
        .unwrap();
    let Err(error) = timeout(WAIT, result).await.unwrap().unwrap() else {
        panic!("an occupied account must reject another sign-in");
    };
    assert_eq!(error, "A controller still owns this account’s drafts.");

    let (a_attempt, client) = verified_manual_login().await;
    let mut cancelled = router
        .begin_manual(a_attempt.clone(), Some(&visit), Some(handle(2)), 1)
        .unwrap();
    let result = router
        .submit_manual(&mut cancelled, &a_attempt, client)
        .unwrap();
    assert!(cancelled.cancel());
    assert!(
        timeout(WAIT, result)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .is_none()
    );

    assert!(router.is_foreground(&visit));
    let mut detached = detached;
    assert!(matches!(
        detached.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert!(router.foreground(
        &visit,
        Command::Edit(
            7,
            crate::workspace::Destination {
                room: "room".into(),
                root: None
            },
            crate::workspace::Draft {
                edit: 1,
                text: "B retains this edit".into()
            }
        )
    ));
    assert!(
        timeout(WAIT, router.stop_foreground(&visit, ExitMode::Save))
            .await
            .unwrap()
    );
    assert!(timeout(WAIT, task).await.unwrap().unwrap().is_none());
}

fn dispatcher() -> Dispatcher<fn(&Activation) -> ForegroundPorts> {
    Dispatcher {
        runtime: AccountRuntime::default(),
        draft_publication: DraftPublication::default(),
        tasks: Vec::new(),
        add_rollbacks: Vec::new(),
        pending_add_rollbacks: Vec::new(),
        ended_with_drafts: Vec::new(),
        deferred_expiries: Vec::new(),
        foreground: None,
        owner_reservation: None,
        route: Route::default(),
        events: mpsc::unbounded_channel().0,
        publications: mpsc::unbounded_channel().0,
        ports: |_| ForegroundPorts::default(),
    }
}

#[tokio::test]
async fn draft_check_still_checks_b_after_a_refuses() {
    let mut dispatcher = dispatcher();
    let mut register = |account| {
        let (commands, input) = mpsc::unbounded_channel();
        let key = AccountKey::new(format!("https://{account}.fixture.invalid"), "same-user");
        let id = dispatcher
            .runtime
            .reserve(key, Some(handle(account)))
            .unwrap();
        assert!(dispatcher.runtime.install(&id, commands).is_ok());
        let task = tokio::spawn(std::future::pending::<WorkerExit>());
        let abort = task.abort_handle();
        dispatcher.tasks.push((id, WorkerTask::Running(task)));
        (input, abort)
    };
    let (mut a, stop_a) = register(1);
    let (mut b, stop_b) = register(2);

    let ready = timeout(WAIT, async {
        let mut check = std::pin::pin!(dispatcher.check_drafts());
        let Some(WorkerCommand::CheckDrafts(reply_a)) = (tokio::select! {
            command = a.recv() => command,
            _ = &mut check => panic!("draft check finished before A replied"),
        }) else {
            panic!("expected a draft check for A");
        };
        reply_a.send(false).unwrap();
        let Some(WorkerCommand::CheckDrafts(reply_b)) = (tokio::select! {
            command = b.recv() => command,
            _ = &mut check => panic!("draft check skipped B after A refused"),
        }) else {
            panic!("expected a draft check for B");
        };
        reply_b.send(true).unwrap();
        check.await
    })
    .await
    .expect("both draft owners must receive their checks");
    assert!(!ready);
    stop_a.abort();
    stop_b.abort();
}

#[test]
fn system_quit_retries_after_a_refuses_and_b_saves_without_resending() {
    use crate::{
        Postroom, UiState,
        draft_io::DraftWriter,
        shutdown::{self, DrainError},
        workspace::{Destination, Draft},
    };
    use local_state::{LocalState, PendingSend};
    use std::{cell::Cell, collections::HashMap, rc::Rc, sync::atomic::AtomicBool};

    i_slint_backend_testing::init_no_event_loop();
    let ui = Postroom::new().unwrap();
    // Both synchronous drains use Handle::block_on with live workers.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let profile = tempfile::tempdir().unwrap();
    let server_a = "https://a.fixture.invalid";
    let server_b = "https://b.fixture.invalid";
    let open = |server| LocalState::open_at(profile.path(), server, "same-user").unwrap();
    let pending = PendingSend {
        pending_id: "b-uncertain-send".into(),
        channel_id: "room".into(),
        root_id: None,
        body: "B's already submitted text".into(),
        file_ids: vec![],
    };
    open(server_b).record_send(&pending).unwrap();
    let room = Destination {
        room: "room".into(),
        root: None,
    };
    let last_a = Draft {
        edit: 1,
        text: "A's last editor text".into(),
    };
    let last_b = Draft {
        edit: 1,
        text: "B's last editor text".into(),
    };
    let a_ready = Arc::new(AtomicBool::new(false));
    let b_checks = Arc::new(AtomicUsize::new(0));
    let (dispatch, b, task) = runtime.block_on(async {
        let mut dispatcher = dispatcher();
        let mut register = |account, server, ready: Arc<AtomicBool>, checks: Arc<AtomicUsize>| {
            let id = dispatcher
                .runtime
                .reserve(AccountKey::new(server, "same-user"), Some(handle(account)))
                .unwrap();
            let (commands, mut input) = mpsc::unbounded_channel();
            let writer = DraftWriter::start(open(server), || {}).unwrap();
            if account == 1 {
                assert!(writer.edit(room.clone(), last_a.clone()));
            }
            let task = tokio::spawn(async move {
                let mut last_revision = 0;
                while let Some(command) = input.recv().await {
                    match command {
                        WorkerCommand::Activate(_, _, reply) => reply.send(true).unwrap(),
                        WorkerCommand::Foreground(_, Command::Edit(_, key, draft)) => {
                            if draft.edit > last_revision {
                                last_revision = draft.edit;
                                assert!(writer.edit(key, draft));
                            }
                        }
                        WorkerCommand::CheckDrafts(reply) => {
                            checks.fetch_add(1, Ordering::Relaxed);
                            reply
                                .send(ready.load(Ordering::Acquire) && writer.fence())
                                .unwrap();
                        }
                        WorkerCommand::Stop(ExitMode::Save, reply) => {
                            let saved = writer.finish(ExitMode::Save);
                            reply.send(saved).unwrap();
                            return WorkerExit::Stopped(saved);
                        }
                        _ => panic!("a system save must not resend or discard"),
                    }
                }
                panic!("the dispatcher dropped an unstopped writer");
            });
            dispatcher.runtime.install(&id, commands).unwrap();
            dispatcher
                .tasks
                .push((id.clone(), WorkerTask::Running(task)));
            id
        };
        register(1, server_a, a_ready.clone(), Arc::new(AtomicUsize::new(0)));
        let b = register(
            2,
            server_b,
            Arc::new(AtomicBool::new(true)),
            b_checks.clone(),
        );
        dispatcher
            .handoff(&b, handle(2), SwitchTicket::default(), || Ok(Some(())))
            .await
            .unwrap();
        let b = dispatcher.foreground.clone().unwrap();
        let (input, requests) = mpsc::unbounded_channel();
        let (_events, publications) = mpsc::unbounded_channel();
        let dispatch = Handle {
            input,
            latest: Default::default(),
            route: dispatcher.route.clone(),
        };
        let task = tokio::spawn(dispatcher.run(requests, publications, |_, _, _| async {
            panic!("a system save must not switch accounts")
        }));
        (dispatch, b, task)
    });

    let state = Arc::new(Mutex::new(UiState {
        pending: HashMap::from([(room, last_b.clone())]),
        draft_display: b.ports.draft_display.clone(),
        ..Default::default()
    }));
    let shutdown = shutdown::Shutdown::default();
    shutdown::wire_managed_exit(
        &shutdown,
        &ui,
        Some((&state, &b.activation, &b.ports)),
        &dispatch,
        runtime.handle(),
    );
    let finalized = Rc::new(Cell::new(0));
    let count = finalized.clone();
    shutdown.install(move |_, managed| {
        assert!(managed);
        count.set(count.get() + 1);
        Ok(())
    });

    // The native window is destroyed while A is refusing its save.
    shutdown.finish(&ui);
    assert!(matches!(shutdown.result(), Err(DrainError::Unconfirmed)));
    assert_eq!(finalized.get(), 0);
    assert!(dispatch.is_foreground(&b.activation));
    assert_eq!(b_checks.load(Ordering::Relaxed), 1);
    assert_eq!(open(server_b).try_draft("room", None).unwrap(), last_b.text);
    assert_eq!(
        open(server_b).pending_sends().unwrap(),
        vec![pending.clone()]
    );

    // Returning from ui.run retries the same drain once A is ready.
    a_ready.store(true, Ordering::Release);
    shutdown.finish(&ui);
    shutdown.result().unwrap();
    shutdown.finish(&ui);
    assert_eq!(finalized.get(), 1);
    assert_eq!(b_checks.load(Ordering::Relaxed), 2);
    assert!(runtime.block_on(task).unwrap().is_none());
    assert_eq!(open(server_a).try_draft("room", None).unwrap(), last_a.text);
    assert_eq!(open(server_b).try_draft("room", None).unwrap(), last_b.text);
    assert_eq!(open(server_b).pending_sends().unwrap(), vec![pending]);
}

#[tokio::test]
async fn abandoning_a_requested_owner_transfer_keeps_its_slot_reserved() {
    let (dispatch, _events, task) = spawn(
        |_, _, _| async { panic!("a reserve must not verify or start a worker") },
        |_| ForegroundPorts::default(),
    );
    let identity = OwnerIdentity {
        epoch: 5,
        server: "https://fixture.invalid".into(),
        user: "user".into(),
        handle: handle(1),
    };
    let reserved = dispatch.reserve_owner(identity.clone()).await.unwrap();
    assert!(dispatch.reserve_owner(identity.clone()).await.is_none());
    drop(reserved);
    let mut reserved = dispatch.reserve_owner(identity.clone()).await.unwrap();
    reserved.mark_transfer_requested();
    drop(reserved);
    assert!(dispatch.reserve_owner(identity).await.is_none());
    drop(dispatch);
    assert!(timeout(WAIT, task).await.unwrap().unwrap().is_some());
}

type Barrier = (oneshot::Sender<()>, oneshot::Receiver<()>);

fn install(
    dispatcher: &mut Dispatcher<fn(&Activation) -> ForegroundPorts>,
    account: u8,
    detach: Option<Barrier>,
    stop: Option<Barrier>,
) -> WorkerId {
    install_generation(dispatcher, account, handle(account), detach, stop)
}

fn install_generation(
    dispatcher: &mut Dispatcher<fn(&Activation) -> ForegroundPorts>,
    account: u8,
    generation: SessionHandle,
    detach: Option<Barrier>,
    stop: Option<Barrier>,
) -> WorkerId {
    install_for_key(
        dispatcher,
        AccountKey::new(format!("https://{account}.fixture.invalid"), "same-user"),
        generation,
        detach,
        stop,
    )
}

fn install_for_key(
    dispatcher: &mut Dispatcher<fn(&Activation) -> ForegroundPorts>,
    key: AccountKey,
    generation: SessionHandle,
    mut detach: Option<Barrier>,
    mut stop: Option<Barrier>,
) -> WorkerId {
    let (commands, mut input) = mpsc::unbounded_channel();
    let id = dispatcher.runtime.reserve(key, Some(generation)).unwrap();
    let route = dispatcher.route.clone();
    let task = tokio::spawn(async move {
        while let Some(command) = input.recv().await {
            match command {
                WorkerCommand::Activate(activation, _, reply) => {
                    assert!(route_is_current(&route, &activation));
                    reply.send(true).unwrap();
                }
                WorkerCommand::Deactivate(_, reply) => {
                    if let Some((arrived, released)) = detach.take() {
                        arrived.send(()).unwrap();
                        released.await.unwrap();
                    }
                    reply.send(true).unwrap();
                }
                WorkerCommand::Foreground(visit, Command::Edit(..)) => {
                    assert!(
                        route_is_current(&route, &visit),
                        "queued edit lost its foreground"
                    );
                }
                WorkerCommand::CheckDrafts(reply) => reply.send(true).unwrap(),
                WorkerCommand::Stop(mode, reply) => {
                    assert_eq!(mode, ExitMode::Save);
                    reply.send(true).unwrap();
                    if let Some((arrived, released)) = stop.take() {
                        arrived.send(()).unwrap();
                        released.await.unwrap();
                    }
                    return WorkerExit::Stopped(true);
                }
                _ => panic!("unexpected worker command"),
            }
        }
        WorkerExit::Stopped(true)
    });
    assert!(dispatcher.runtime.install(&id, commands).is_ok());
    dispatcher
        .tasks
        .push((id.clone(), WorkerTask::Running(task)));
    id
}

#[test]
fn notification_receiver_is_one_shot_and_closes_across_a_b_a() {
    use crate::{
        Accounts, AddOffer, ManagedAccounts, ManagedWorkspace, Postroom, UiState,
        notifications::{Alerts, Presenter},
        wire_managed_add,
    };
    use slint::ComponentHandle;
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
        sync::Mutex,
    };

    #[derive(Default)]
    struct MockPresenter {
        clears: Cell<usize>,
    }

    impl Presenter for MockPresenter {
        fn deliver(&self, _: u64, _: mm_client::PreparedNotification) {
            panic!("this test supplies no alerts to display");
        }

        fn discard(&self, _: uuid::Uuid) {}

        fn clear(&self) {
            self.clears.set(self.clears.get() + 1);
        }

        fn badge(&self, _: u64) {}
    }

    crate::run_add_ui_test(WAIT, async {
        let mut dispatcher = dispatcher();
        let origin = |account| format!("https://{account}.fixture.invalid/");
        let mut install = |account| {
            let server = origin(account);
            let key = AccountKey::new(server.clone(), "same-user");
            let id = dispatcher
                .runtime
                .reserve(key, Some(handle(account)))
                .unwrap();
            let (commands, mut requests) = mpsc::unbounded_channel();
            let task = tokio::spawn(async move {
                let mut notifications = None;
                while let Some(command) = requests.recv().await {
                    match command {
                        WorkerCommand::Activate(_, ports, reply) => {
                            assert!(notifications.is_none());
                            let sender = ports
                                .notifications
                                .expect("visit has no notification sender");
                            assert_eq!(sender.capacity(), NOTIFICATION_CAPACITY);
                            notifications = Some(sender);
                            reply.send(true).unwrap();
                        }
                        WorkerCommand::Deactivate(_, reply) => {
                            drop(notifications.take().expect("detached visit held no sender"));
                            reply.send(true).unwrap();
                        }
                        WorkerCommand::Foreground(
                            _,
                            Command::CancelPendingNavigation {
                                epoch,
                                intent,
                                reply,
                            },
                        ) => {
                            reply
                                .send(Some(crate::Snapshot {
                                    signed_in: true,
                                    server: server.clone(),
                                    epoch,
                                    intent,
                                    ..Default::default()
                                }))
                                .unwrap();
                        }
                        WorkerCommand::CheckDrafts(reply) => reply.send(true).unwrap(),
                        WorkerCommand::Stop(ExitMode::Save, reply) => {
                            drop(notifications.take());
                            reply.send(true).unwrap();
                            return WorkerExit::Stopped(true);
                        }
                        _ => panic!("unexpected worker command"),
                    }
                }
                panic!("worker ended without Save");
            });
            dispatcher.runtime.install(&id, commands).unwrap();
            dispatcher
                .tasks
                .push((id.clone(), WorkerTask::Running(task)));
            id
        };
        let a = install(1);
        let b = install(2);
        let router = Handle {
            input: mpsc::unbounded_channel().0,
            latest: Default::default(),
            route: dispatcher.route.clone(),
        };

        let ui = Postroom::new().unwrap();
        ui.show().unwrap();
        let presenter = Rc::new(MockPresenter::default());
        let alerts = Rc::new(Alerts::for_test(presenter.clone()));
        let accounts = Rc::new(ManagedAccounts {
            alerts: Some(alerts.clone()),
            ..Default::default()
        });
        let workspace = |foreground: &Foreground, account| ManagedWorkspace {
            foreground: foreground.clone().into(),
            state: Arc::new(Mutex::new(UiState {
                adding_account: accounts.login.borrow().add_gate(),
                view: Arc::new(crate::Snapshot {
                    signed_in: true,
                    server: origin(account),
                    ..Default::default()
                }),
                ..Default::default()
            })),
        };

        dispatcher
            .handoff(&a, handle(1), SwitchTicket::default(), || Ok(Some(())))
            .await
            .unwrap();
        let a1 = dispatcher.foreground.clone().unwrap();
        assert!(a1.ports.notifications.is_none());
        let active = ManagedWorkspace {
            foreground: a1.clone().into(),
            state: Arc::new(Mutex::new(UiState {
                adding_account: accounts.login.borrow().add_gate(),
                ..Default::default()
            })),
        };
        let expected_server = origin(1);
        active.render(
            &ui,
            &router,
            &a1.activation,
            Arc::new(crate::Snapshot {
                signed_in: true,
                server: expected_server.clone(),
                ..Default::default()
            }),
        );
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(35));
        let first = Rc::new(RefCell::new(Some(active)));
        accounts.bind_notifications(&ui, &router, first.borrow().as_ref());
        assert_eq!(
            alerts.bound_activation_for_test().as_ref(),
            Some(&a1.activation)
        );
        assert_eq!(alerts.receiver_is_closed_for_test(), Some(false));
        assert!(router.take_notifications(&a1.activation).is_none());

        wire_managed_add(
            &ui,
            &tokio::runtime::Handle::current(),
            router.clone(),
            first.clone(),
            accounts.clone(),
        );
        accounts.add_offer.replace(Some(AddOffer {
            source: a1.activation.clone(),
            scope: router.exit_scope(Some(&a1.activation)).unwrap(),
            handle: a1.handle.clone(),
            revision: 1,
        }));
        let controls = ui.global::<Accounts>();
        controls.set_can_add(true);
        assert!(
            controls.get_add_enabled(),
            "the synthetic A visit must be ready for Add"
        );
        ui.invoke_open_accounts();
        assert!(ui.get_accounts_open());
        assert_eq!(ui.get_server_address().as_str(), expected_server.as_str());
        let before_add = presenter.clears.get();
        ui.global::<Accounts>().invoke_add_account();
        crate::wait_for_add_form(&ui).await;
        assert!(ui.get_account_add_open());
        assert_eq!(presenter.clears.get(), before_add + 1);
        ui.global::<Accounts>().invoke_add_account();
        assert_eq!(presenter.clears.get(), before_add + 1);
        ui.global::<Accounts>().invoke_cancel_add();
        assert!(!ui.get_account_add_open());
        assert_eq!(
            alerts.bound_activation_for_test().as_ref(),
            Some(&a1.activation)
        );
        assert_eq!(alerts.receiver_is_closed_for_test(), Some(false));

        let cancelled = SwitchTicket::default();
        assert!(cancelled.cancel());
        dispatcher
            .handoff(&b, handle(2), cancelled, || {
                panic!("cancelled switch confirmed")
            })
            .await
            .unwrap();
        assert_eq!(
            alerts.bound_activation_for_test().as_ref(),
            Some(&a1.activation)
        );
        assert_eq!(alerts.receiver_is_closed_for_test(), Some(false));

        dispatcher
            .handoff(&b, handle(2), SwitchTicket::default(), || Ok(Some(())))
            .await
            .unwrap();
        let b1 = dispatcher.foreground.clone().unwrap();
        assert_eq!(alerts.receiver_is_closed_for_test(), Some(true));
        assert!(router.take_notifications(&a1.activation).is_none());
        accounts.bind_notifications(&ui, &router, Some(&workspace(&b1, 2)));
        assert_eq!(
            alerts.bound_activation_for_test().as_ref(),
            Some(&b1.activation)
        );
        assert_eq!(alerts.receiver_is_closed_for_test(), Some(false));
        assert!(router.take_notifications(&b1.activation).is_none());

        dispatcher
            .handoff(&a, handle(1), SwitchTicket::default(), || Ok(Some(())))
            .await
            .unwrap();
        let a2 = dispatcher.foreground.clone().unwrap();
        assert_eq!(alerts.receiver_is_closed_for_test(), Some(true));
        assert_eq!(a1.activation.worker_id(), a2.activation.worker_id());
        assert_ne!(a1.activation, a2.activation);
        assert!(router.take_notifications(&a1.activation).is_none());
        assert!(router.take_notifications(&b1.activation).is_none());
        accounts.bind_notifications(&ui, &router, Some(&workspace(&a2, 1)));
        assert_eq!(
            alerts.bound_activation_for_test().as_ref(),
            Some(&a2.activation)
        );
        assert_eq!(alerts.receiver_is_closed_for_test(), Some(false));
        assert!(router.take_notifications(&a2.activation).is_none());
        assert!(dispatcher.stop_all(ExitMode::Save).await);
        assert_eq!(alerts.receiver_is_closed_for_test(), Some(true));
        alerts.shutdown();
        assert!(alerts.bound_activation_for_test().is_none());
        ui.hide().unwrap();
    });
}

#[tokio::test]
async fn cancel_during_detach_restores_a_without_selecting_b() {
    let mut dispatcher = dispatcher();
    let (arrived, detaching) = oneshot::channel();
    let (release, released) = oneshot::channel();
    let a = install(&mut dispatcher, 1, Some((arrived, released)), None);
    let b = install(&mut dispatcher, 2, None, None);
    dispatcher
        .handoff(&a, handle(1), SwitchTicket::default(), || Ok(Some(())))
        .await
        .unwrap();
    let first = dispatcher.foreground.as_ref().unwrap().activation.clone();
    let router = Handle {
        input: mpsc::unbounded_channel().0,
        latest: Default::default(),
        route: dispatcher.route.clone(),
    };
    assert!(router.foreground(
        &first,
        Command::Edit(
            0,
            crate::workspace::Destination {
                room: "room".into(),
                root: None
            },
            crate::workspace::Draft {
                text: "last accepted edit".into(),
                edit: 1
            },
        ),
    ));
    let ticket = SwitchTicket::default();
    let cancel = ticket.clone();

    let handoff = dispatcher.complete_selection(
        ReadyWorker {
            id: b.clone(),
            started_for_switch: false,
        },
        handle(2),
        ticket,
        || panic!("cancelled switch wrote to the catalog"),
    );
    let cancellation = async {
        detaching.await.unwrap();
        assert!(cancel.cancel());
        release.send(()).unwrap();
    };
    let (outcome, ()) = timeout(WAIT, async { tokio::join!(handoff, cancellation) })
        .await
        .unwrap();
    outcome.unwrap();
    let restored = &dispatcher.foreground.as_ref().unwrap().activation;
    assert_eq!(restored.worker_id(), &a);
    assert_ne!(restored, &first);
    assert!(!route_is_current(&dispatcher.route, &first));
    let b_key = AccountKey::new("https://2.fixture.invalid", "same-user");
    assert_eq!(
        dispatcher.runtime.ready_for(&b_key, &Some(handle(2))),
        Some(&b)
    );
    assert!(dispatcher.stop_all(ExitMode::Save).await);
}

#[tokio::test]
async fn catalog_failure_restores_a_and_a_b_a_rejects_the_queued_a_frame() {
    let mut dispatcher = dispatcher();
    let a = install(&mut dispatcher, 1, None, None);
    let b = install(&mut dispatcher, 2, None, None);
    let persisted = AtomicUsize::new(0);
    for (worker, n) in [(&a, 1), (&b, 2), (&a, 1)] {
        let queued = dispatcher
            .foreground
            .as_ref()
            .map(|view| view.activation.clone());
        dispatcher
            .handoff(worker, handle(n), SwitchTicket::default(), || {
                persisted.store(n.into(), Ordering::Release);
                Ok(Some(()))
            })
            .await
            .unwrap();
        if let Some(queued) = queued {
            assert!(!route_is_current(&dispatcher.route, &queued));
        }
    }
    let before = dispatcher.foreground.as_ref().unwrap().activation.clone();
    let result = dispatcher
        .handoff(&b, handle(2), SwitchTicket::default(), || {
            Err(local_state::Error::CredentialStoreAccessFailed)
        })
        .await;
    assert!(result.is_err());
    let restored = &dispatcher.foreground.as_ref().unwrap().activation;
    assert_eq!(restored.worker_id(), &a);
    assert_ne!(restored, &before);
    assert_eq!(persisted.load(Ordering::Acquire), 1);
    assert!(dispatcher.stop_all(ExitMode::Save).await);
}

#[tokio::test]
async fn stop_waits_for_the_worker_join_after_its_ack() {
    let mut dispatcher = dispatcher();
    let (arrived, acknowledged) = oneshot::channel();
    let (release, released) = oneshot::channel();
    let a = install(&mut dispatcher, 1, None, Some((arrived, released)));
    {
        let stop = dispatcher.stop_worker(&a, ExitMode::Save);
        tokio::pin!(stop);
        tokio::select! {
            _ = &mut stop => panic!("stop released the slot before the worker exited"),
            result = acknowledged => result.unwrap(),
        }
        release.send(()).unwrap();
        assert!(timeout(WAIT, stop).await.unwrap());
    }
    let key = AccountKey::new("https://1.fixture.invalid", "same-user");
    assert!(dispatcher.runtime.reserve(key, Some(handle(1))).is_ok());
}

#[tokio::test]
async fn quit_from_an_old_visit_cannot_stop_the_new_foreground() {
    let mut dispatcher = dispatcher();
    let a = install(&mut dispatcher, 1, None, None);
    let b = install(&mut dispatcher, 2, None, None);
    dispatcher
        .handoff(&a, handle(1), SwitchTicket::default(), || Ok(Some(())))
        .await
        .unwrap();
    let old = dispatcher.foreground.as_ref().unwrap().activation.clone();
    dispatcher
        .handoff(&b, handle(2), SwitchTicket::default(), || Ok(Some(())))
        .await
        .unwrap();
    let current = dispatcher.foreground.as_ref().unwrap().activation.clone();
    let (input, requests) = mpsc::unbounded_channel();
    let (_events, publications) = mpsc::unbounded_channel();
    let handle = Handle {
        input,
        latest: Default::default(),
        route: dispatcher.route.clone(),
    };
    let task = tokio::spawn(dispatcher.run(requests, publications, |_, _, _| async {
        panic!("a quit request started a switch")
    }));

    assert!(
        !timeout(
            WAIT,
            handle.stop_foreground(&old, ExitMode::DiscardUnwritten)
        )
        .await
        .unwrap()
    );
    assert!(handle.is_foreground(&current));
    assert!(
        timeout(WAIT, handle.stop_foreground(&current, ExitMode::Save))
            .await
            .unwrap()
    );
    assert!(timeout(WAIT, task).await.unwrap().unwrap().is_none());
}

#[tokio::test]
async fn quit_after_session_ended_checks_the_remaining_account_before_discard() {
    let mut dispatcher = dispatcher();
    let a = install(&mut dispatcher, 1, None, None);
    let b = dispatcher
        .runtime
        .reserve(
            AccountKey::new("https://2.fixture.invalid", "same-user"),
            Some(handle(2)),
        )
        .unwrap();
    let (b_commands, mut b_requests) = mpsc::unbounded_channel();
    let checks = Arc::new(AtomicUsize::new(0));
    let observed = checks.clone();
    let b_task = tokio::spawn(async move {
        while let Some(request) = b_requests.recv().await {
            match request {
                WorkerCommand::CheckDrafts(reply) => {
                    observed.fetch_add(1, Ordering::Relaxed);
                    reply.send(false).unwrap();
                }
                WorkerCommand::Stop(ExitMode::DiscardUnwritten, reply) => {
                    reply.send(true).unwrap();
                    return WorkerExit::Stopped(true);
                }
                _ => panic!("quit must check B before stopping it"),
            }
        }
        panic!("quit dropped B's writer")
    });
    dispatcher.runtime.install(&b, b_commands).unwrap();
    dispatcher.tasks.push((b, WorkerTask::Running(b_task)));
    dispatcher
        .handoff(&a, handle(1), SwitchTicket::default(), || Ok(Some(())))
        .await
        .unwrap();
    let (events, mut event_stream) = mpsc::unbounded_channel();
    dispatcher.events = events;
    let (input, requests) = mpsc::unbounded_channel();
    let (worker_events, publications) = mpsc::unbounded_channel();
    let router = Handle {
        input,
        latest: Default::default(),
        route: dispatcher.route.clone(),
    };
    let task = tokio::spawn(dispatcher.run(requests, publications, |_, _, _| async {
        panic!("quit started a switch")
    }));
    assert!(
        worker_events
            .send((a, WorkerEvent::SessionEnded(None)))
            .is_ok()
    );
    assert!(matches!(
        timeout(WAIT, event_stream.recv()).await.unwrap(),
        Some(Event::Foreground(None))
    ));
    let vacant = router.exit_scope(None).unwrap();
    assert!(
        !timeout(WAIT, router.stop_scoped(vacant, ExitMode::Save))
            .await
            .unwrap()
    );
    assert_eq!(checks.load(Ordering::Relaxed), 1);
    assert!(
        timeout(WAIT, router.stop_scoped(vacant, ExitMode::DiscardUnwritten))
            .await
            .unwrap()
    );
    assert!(timeout(WAIT, task).await.unwrap().unwrap().is_none());
}

#[tokio::test]
async fn vacant_quit_scope_is_stale_after_a_visit_even_if_the_route_is_vacant_again() {
    let mut dispatcher = dispatcher();
    let (input, requests) = mpsc::unbounded_channel();
    let (_worker_events, publications) = mpsc::unbounded_channel();
    let router = Handle {
        input,
        latest: Default::default(),
        route: dispatcher.route.clone(),
    };
    let old_vacancy = router.exit_scope(None).unwrap();
    let b = install(&mut dispatcher, 2, None, None);
    dispatcher
        .handoff(&b, handle(2), SwitchTicket::default(), || Ok(Some(())))
        .await
        .unwrap();
    let visit = dispatcher.foreground.as_ref().unwrap().activation.clone();
    assert!(dispatcher.deactivate(&visit).await);
    dispatcher.clear_foreground();
    let new_vacancy = router.exit_scope(None).unwrap();
    let task = tokio::spawn(dispatcher.run(requests, publications, |_, _, _| async {
        panic!("quit started a switch")
    }));
    assert!(
        !timeout(
            WAIT,
            router.stop_scoped(old_vacancy, ExitMode::DiscardUnwritten)
        )
        .await
        .unwrap()
    );
    assert!(
        timeout(WAIT, router.stop_scoped(new_vacancy, ExitMode::Save))
            .await
            .unwrap()
    );
    assert!(timeout(WAIT, task).await.unwrap().unwrap().is_none());
}

#[tokio::test]
async fn refused_save_leaves_the_visit_available_until_explicit_discard() {
    let mut dispatcher = dispatcher();
    let id = dispatcher
        .runtime
        .reserve(
            AccountKey::new("https://fixture.invalid", "same-user"),
            Some(handle(1)),
        )
        .unwrap();
    let (commands, mut receive) = mpsc::unbounded_channel();
    let worker = tokio::spawn(async move {
        while let Some(command) = receive.recv().await {
            match command {
                WorkerCommand::Activate(_, _, reply) => reply.send(true).unwrap(),
                WorkerCommand::CheckDrafts(reply) => reply.send(false).unwrap(),
                WorkerCommand::Stop(ExitMode::DiscardUnwritten, reply) => {
                    reply.send(true).unwrap();
                    return WorkerExit::Stopped(true);
                }
                _ => panic!("a refused save must not stop the worker"),
            }
        }
        panic!("the writer was dropped before explicit discard");
    });
    dispatcher.runtime.install(&id, commands).unwrap();
    dispatcher
        .tasks
        .push((id.clone(), WorkerTask::Running(worker)));
    dispatcher
        .handoff(&id, handle(1), SwitchTicket::default(), || Ok(Some(())))
        .await
        .unwrap();
    let active = dispatcher.foreground.as_ref().unwrap().activation.clone();
    let (input, requests) = mpsc::unbounded_channel();
    let (_events, publications) = mpsc::unbounded_channel();
    let handle = Handle {
        input,
        latest: Default::default(),
        route: dispatcher.route.clone(),
    };
    let task = tokio::spawn(dispatcher.run(requests, publications, |_, _, _| async {
        panic!("a quit request started a switch")
    }));

    assert!(
        !timeout(WAIT, handle.stop_foreground(&active, ExitMode::Save))
            .await
            .unwrap()
    );
    assert!(handle.is_foreground(&active));
    assert!(
        timeout(
            WAIT,
            handle.stop_foreground(&active, ExitMode::DiscardUnwritten)
        )
        .await
        .unwrap()
    );
    assert!(timeout(WAIT, task).await.unwrap().unwrap().is_none());
}

#[tokio::test]
async fn failed_join_does_not_release_the_account_reservation() {
    let mut dispatcher = dispatcher();
    let key = AccountKey::new("https://fixture.invalid", "same-user");
    let id = dispatcher
        .runtime
        .reserve(key.clone(), Some(generation(1, 1)))
        .unwrap();
    let (commands, receive) = mpsc::unbounded_channel();
    drop(receive);
    dispatcher.runtime.install(&id, commands).unwrap();
    let task =
        tokio::spawn(async { panic!("worker exited without confirming its writer stopped") });
    dispatcher
        .tasks
        .push((id.clone(), WorkerTask::Running(task)));

    assert!(!dispatcher.stop_worker(&id, ExitMode::Save).await);
    assert_eq!(
        dispatcher.runtime.reserve(key, Some(generation(1, 2))),
        Err(id)
    );
    assert!(!dispatcher.check_drafts().await);
}

#[tokio::test]
async fn discard_preserves_foreground_when_another_worker_already_failed_its_join() {
    use crate::{
        draft_io::DraftWriter,
        workspace::{Destination, Draft},
    };

    let mut dispatcher = dispatcher();
    let profile = tempfile::tempdir().unwrap();
    let open = || {
        local_state::LocalState::open_at(profile.path(), "https://2.fixture.invalid", "same-user")
            .unwrap()
    };
    open().set_draft("room", None, "saved draft").unwrap();
    let writer = dispatcher
        .draft_publication
        .sync_scope(|| DraftWriter::start(open(), || {}).unwrap());
    let release_editor = writer.pause();
    assert!(writer.edit(
        Destination {
            room: "room".into(),
            root: None,
        },
        Draft {
            edit: 1,
            text: "last foreground edit".into(),
        },
    ));
    let b = install(&mut dispatcher, 2, None, None);
    dispatcher
        .handoff(&b, handle(2), SwitchTicket::default(), || Ok(Some(())))
        .await
        .unwrap();
    let visit = dispatcher.foreground.as_ref().unwrap().activation.clone();
    let a_key = AccountKey::new("https://1.fixture.invalid", "same-user");
    let a = dispatcher
        .runtime
        .reserve(a_key.clone(), Some(handle(1)))
        .unwrap();
    let (commands, receive) = mpsc::unbounded_channel();
    dispatcher.runtime.install(&a, commands).unwrap();
    let task: JoinHandle<WorkerExit> =
        tokio::spawn(async { panic!("A lost its writer acknowledgement") });
    timeout(WAIT, async {
        while !task.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(receive);
    dispatcher
        .tasks
        .push((a.clone(), WorkerTask::Running(task)));

    assert!(!dispatcher.stop_all(ExitMode::DiscardUnwritten).await);
    assert!(route_is_current(&dispatcher.route, &visit));
    assert!(dispatcher.runtime.foreground(&visit).is_some());
    release_editor.send(()).unwrap();
    assert!(
        writer.fence(),
        "a refused Discard must leave the live writer usable"
    );
    assert!(writer.finish(ExitMode::Save));
    assert_eq!(
        open().try_draft("room", None).unwrap(),
        "last foreground edit"
    );
    assert_eq!(
        dispatcher.runtime.reserve(a_key, Some(generation(1, 2))),
        Err(a)
    );
    dispatcher.clear_foreground();
    assert!(dispatcher.stop_worker(&b, ExitMode::Save).await);
}

#[tokio::test]
async fn cancelled_add_waits_for_a_successful_save_before_rollback() {
    for saved in [true, false] {
        let mut dispatcher = dispatcher();
        let (events, mut output) = mpsc::unbounded_channel();
        dispatcher.events = events;
        let (commands, mut input) = mpsc::unbounded_channel();
        let id = dispatcher
            .runtime
            .reserve(
                AccountKey::new("http://127.0.0.1:8002", "same-user"),
                Some(handle(2)),
            )
            .unwrap();
        dispatcher.runtime.install(&id, commands).unwrap();
        let task = tokio::spawn(async move {
            let Some(WorkerCommand::Stop(ExitMode::Save, reply)) = input.recv().await else {
                panic!("expected the first save request")
            };
            reply.send(false).unwrap();
            let Some(WorkerCommand::CheckDrafts(reply)) = input.recv().await else {
                panic!("Quit must confirm that the original writer is ready");
            };
            reply.send(true).unwrap();
            let Some(WorkerCommand::Stop(ExitMode::Save, reply)) = input.recv().await else {
                panic!("expected a retry for the same writer")
            };
            reply.send(saved).unwrap();
            WorkerExit::Stopped(saved)
        });
        dispatcher
            .tasks
            .push((id.clone(), WorkerTask::Running(task)));
        let ticket = SwitchTicket::default();
        assert!(ticket.cancel());
        dispatcher.add_rollbacks.push((
            id.clone(),
            AddRollback {
                handle: handle(2),
                source: handle(1),
                revision: 1,
                ticket,
            },
        ));

        assert!(!dispatcher.stop_worker(&id, ExitMode::Save).await);
        assert_eq!(dispatcher.add_rollbacks.len(), 1);
        assert!(output.try_recv().is_err());

        assert!(!dispatcher.stop_all(ExitMode::Save).await);
        assert!(dispatcher.add_rollbacks.is_empty());
        assert_eq!(dispatcher.pending_add_rollbacks.len(), usize::from(saved));
        // No fixture catalog is scoped here, so attempting the actual forget
        // is observable as a storage error. A negative terminal Save must
        // instead warn that the saved account was kept.
        let Event::Failed(error) = output.try_recv().unwrap() else {
            panic!("missing rollback result")
        };
        if saved {
            assert_eq!(
                error,
                local_state::Error::CredentialStoreAccessFailed.to_string()
            );
            assert!(!dispatcher.stop_all(ExitMode::Save).await);
            assert_eq!(dispatcher.pending_add_rollbacks.len(), 1);
            let Event::Failed(retry_error) = output.try_recv().unwrap() else {
                panic!("missing rollback retry result");
            };
            assert_eq!(retry_error, error);
        } else {
            assert!(error.ends_with("Its sign-in was kept."));
        }
    }
}

#[tokio::test]
async fn stopped_start_releases_the_reservation_for_a_new_generation() {
    let mut dispatcher = dispatcher();
    let key = AccountKey::new("https://fixture.invalid", "same-user");
    let first = dispatcher
        .runtime
        .reserve(key.clone(), Some(generation(1, 1)))
        .unwrap();

    let exit = tokio::spawn(async { WorkerExit::Stopped(false) }).await;
    let outcome = dispatcher.register_start(
        first.clone(),
        Err(StartFailure {
            message: "Local storage unavailable".into(),
            exit,
        }),
    );
    assert_eq!(outcome.err().as_deref(), Some("Local storage unavailable"));
    assert!(dispatcher.tasks.is_empty());
    assert!(dispatcher.check_drafts().await);
    let retry = dispatcher
        .runtime
        .reserve(key, Some(generation(1, 2)))
        .unwrap();
    assert_ne!(retry, first);
}

#[tokio::test]
async fn unconfirmed_start_preserves_the_reservation_and_other_foreground() {
    let mut dispatcher = dispatcher();
    let active = install(&mut dispatcher, 1, None, None);
    dispatcher
        .handoff(&active, handle(1), SwitchTicket::default(), || Ok(Some(())))
        .await
        .unwrap();
    let activation = dispatcher.foreground.as_ref().unwrap().activation.clone();
    let key = AccountKey::new("https://2.fixture.invalid", "same-user");
    let starting = dispatcher
        .runtime
        .reserve(key.clone(), Some(generation(2, 1)))
        .unwrap();

    let task = tokio::spawn(std::future::pending::<WorkerExit>());
    task.abort();
    let outcome = dispatcher.register_start(
        starting.clone(),
        Err(StartFailure {
            message: "Startup interrupted".into(),
            exit: task.await,
        }),
    );
    assert_eq!(outcome.err().as_deref(), Some("Startup interrupted"));
    assert_eq!(
        dispatcher.runtime.reserve(key, Some(generation(2, 2))),
        Err(starting)
    );
    assert!(!dispatcher.stop_all(ExitMode::DiscardUnwritten).await);
    assert!(route_is_current(&dispatcher.route, &activation));
    assert!(dispatcher.runtime.foreground(&activation).is_some());

    dispatcher.clear_foreground();
    assert!(dispatcher.stop_worker(&active, ExitMode::Save).await);
}

#[tokio::test]
async fn closing_dispatcher_input_keeps_the_worker_that_refused_save() {
    let mut dispatcher = dispatcher();
    let key = AccountKey::new("https://fixture.invalid", "same-user");
    let id = dispatcher
        .runtime
        .reserve(key.clone(), Some(generation(1, 1)))
        .unwrap();
    let (commands, mut receive) = mpsc::unbounded_channel();
    dispatcher.runtime.install(&id, commands).unwrap();
    let task = tokio::spawn(async move {
        while let Some(WorkerCommand::CheckDrafts(reply)) = receive.recv().await {
            let _ = reply.send(false);
        }
        WorkerExit::Stopped(true)
    });
    dispatcher
        .tasks
        .push((id.clone(), WorkerTask::Running(task)));
    let (send, input) = mpsc::unbounded_channel();
    drop(send);
    let (_events, worker_events) = mpsc::unbounded_channel();

    let mut held = timeout(
        WAIT,
        dispatcher.run(input, worker_events, |_, _, _| async {
            panic!("closed dispatcher input requested a switch")
        }),
    )
    .await
    .unwrap()
    .expect("closing input discarded the worker");
    assert_eq!(held._runtime.reserve(key, Some(generation(1, 2))), Err(id));
}

#[tokio::test]
async fn cancelled_ready_start_joins_before_the_replacement_generation_launches() {
    let mut dispatcher = dispatcher();
    let (detaching, detached) = oneshot::channel();
    let (release_a, release_detach) = oneshot::channel();
    let (b_stopping, b_ack) = oneshot::channel();
    let (release_b, release_join) = oneshot::channel();
    let a = install(&mut dispatcher, 1, Some((detaching, release_detach)), None);
    let b1 = install(&mut dispatcher, 2, None, Some((b_stopping, release_join)));
    dispatcher
        .handoff(&a, handle(1), SwitchTicket::default(), || Ok(Some(())))
        .await
        .unwrap();
    let first = dispatcher.foreground.as_ref().unwrap().activation.clone();
    let ticket = SwitchTicket::default();
    let cancel = ticket.clone();

    let b2_handle = generation(2, 2);
    let catalog_generation = Mutex::new(handle(2));
    {
        let selection = dispatcher.complete_selection(
            ReadyWorker {
                id: b1.clone(),
                started_for_switch: true,
            },
            handle(2),
            ticket,
            || panic!("cancelled B1 wrote the selection"),
        );
        tokio::pin!(selection);
        timeout(WAIT, async {
            tokio::select! {
                _ = &mut selection => panic!("B1 completed before cancellation"),
                arrived = detached => arrived.unwrap(),
            }
            assert!(cancel.cancel());
            *catalog_generation.lock().unwrap() = b2_handle.clone();
            release_a.send(()).unwrap();

            tokio::select! {
                _ = &mut selection => panic!("B1 completed without a Stop acknowledgement"),
                acknowledged = b_ack => acknowledged.unwrap(),
            }
            tokio::select! {
                biased;
                _ = &mut selection => panic!("B1 released its slot on ACK without joining"),
                () = std::future::ready(()) => {}
            }
            release_b.send(()).unwrap();
            selection.await.unwrap();
        })
        .await
        .unwrap();
    }

    assert!(dispatcher.runtime.worker(&b1).is_none());
    let restored = &dispatcher.foreground.as_ref().unwrap().activation;
    assert_eq!(restored.worker_id(), &a);
    assert_ne!(restored, &first);
    let b2 = install_generation(&mut dispatcher, 2, b2_handle.clone(), None, None);
    assert_ne!(b1, b2);
    dispatcher
        .complete_selection(
            ReadyWorker {
                id: b2.clone(),
                started_for_switch: true,
            },
            b2_handle.clone(),
            SwitchTicket::default(),
            || {
                assert_eq!(*catalog_generation.lock().unwrap(), b2_handle);
                Ok(Some(()))
            },
        )
        .await
        .unwrap();
    assert_eq!(
        dispatcher
            .foreground
            .as_ref()
            .unwrap()
            .activation
            .worker_id(),
        &b2
    );
    assert!(dispatcher.stop_all(ExitMode::Save).await);
}

#[path = "add_pending_edit_test.rs"]
mod add_pending_edit_test;
