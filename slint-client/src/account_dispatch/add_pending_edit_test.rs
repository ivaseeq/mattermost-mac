use super::*;
use crate::{
    Accounts, AddOffer, ManagedAccounts, ManagedWorkspace, Postroom, Snapshot,
    draft_io::DraftWriter, wire_managed_add, workspace::Selection as WorkspaceSelection,
};
use i_slint_backend_testing::{init_no_event_loop, mock_elapsed_time};
use slint::ComponentHandle;
use std::{cell::RefCell, rc::Rc};

#[test]
fn add_cancel_persists_the_last_edit_accepted_before_the_form() {
    init_no_event_loop();
    let idle = Arc::new(Mutex::new(None::<oneshot::Sender<()>>));
    let idle_hook = idle.clone();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .on_thread_park(move || {
            if let Some(reached) = idle_hook.lock().unwrap().take() {
                let _ = reached.send(());
            }
        })
        .build()
        .unwrap();
    runtime.block_on(async {
        timeout(WAIT * 3, async {
            const SERVER: &str = "http://127.0.0.1:8123/";
            const USER: &str = "synthetic-a";
            const ROOM: &str = "room";
            const NEW_TEXT: &str = "Last input before opening Add";
            let profile = tempfile::tempdir().unwrap();
            let open = || local_state::LocalState::open_at(profile.path(), SERVER, USER).unwrap();
            let mut store = open();
            store.set_draft(ROOM, None, "Saved before Add").unwrap();
            let writer =
                DraftWriter::start(store, || panic!("fixture draft write failed")).unwrap();
            let mut dispatcher = dispatcher();
            let selected = handle(1);
            let id = dispatcher
                .runtime
                .reserve(AccountKey::new(SERVER, USER), Some(selected.clone()))
                .unwrap();
            let (commands, mut worker_input) = mpsc::unbounded_channel();
            dispatcher.runtime.install(&id, commands).unwrap();
            let edits = Arc::new(AtomicUsize::new(0));
            let delivered = edits.clone();
            let worker = tokio::spawn(async move {
                while let Some(command) = worker_input.recv().await {
                    match command {
                        WorkerCommand::Activate(_, _, reply) => reply.send(true).unwrap(),
                        WorkerCommand::Foreground(_, Command::Edit(_, key, draft)) => {
                            delivered.fetch_add(1, Ordering::Relaxed);
                            assert!(writer.edit(key, draft));
                        }
                        WorkerCommand::CheckDrafts(reply) => reply.send(writer.fence()).unwrap(),
                        WorkerCommand::Stop(ExitMode::Save, reply) => {
                            let saved = writer.finish(ExitMode::Save);
                            reply.send(saved).unwrap();
                            return WorkerExit::Stopped(saved);
                        }
                        _ => panic!("unexpected fixture command"),
                    }
                }
                panic!("worker ended before Save");
            });
            dispatcher
                .tasks
                .push((id.clone(), WorkerTask::Running(worker)));
            dispatcher
                .handoff(&id, selected.clone(), SwitchTicket::default(), || {
                    Ok(Some(()))
                })
                .await
                .unwrap();
            let original = dispatcher.foreground.clone().unwrap();
            let (input, requests) = mpsc::unbounded_channel();
            let (_publish, publications) = mpsc::unbounded_channel();
            let router = Handle {
                input,
                latest: Default::default(),
                route: dispatcher.route.clone(),
            };
            let task = tokio::spawn(dispatcher.run(requests, publications, |_, _, _| async {
                panic!("cancelled Add must not start a switch")
            }));
            let ui = Postroom::new().unwrap();
            ui.show().unwrap();
            let accounts = Rc::new(ManagedAccounts::default());
            #[cfg(target_os = "macos")]
            let file_drop = crate::media::FileDrop::new(
                &ui,
                &crate::Ui::default(),
                &mpsc::unbounded_channel().0,
                &original.ports.navigation,
            );
            let active = ManagedWorkspace::attach(
                &ui,
                runtime.handle(),
                &router,
                original.clone().into(),
                accounts.login.borrow().add_gate(),
                #[cfg(target_os = "macos")]
                &file_drop,
            )
            .unwrap();
            active.render(
                &ui,
                &router,
                &original.activation,
                Arc::new(Snapshot {
                    signed_in: true,
                    server: SERVER.into(),
                    epoch: 1,
                    selection: WorkspaceSelection {
                        room: Some(ROOM.into()),
                        ..Default::default()
                    },
                    draft: crate::workspace::Draft {
                        text: "Saved before Add".into(),
                        edit: 0,
                    },
                    ..Default::default()
                }),
            );
            let workspace = Rc::new(RefCell::new(Some(active)));
            wire_managed_add(&ui, router.clone(), workspace.clone(), accounts.clone());
            accounts.add_offer.replace(Some(AddOffer {
                source: original.activation.clone(),
                scope: router.exit_scope(Some(&original.activation)).unwrap(),
                handle: selected,
                revision: 1,
            }));
            ui.global::<Accounts>().set_can_add(true);
            mock_elapsed_time(Duration::from_millis(32));

            // The single-thread runtime cannot poll the edit relay until the
            // form has opened. Wait for the runtime to drain ready tasks
            // before closing Add, while the relay still sees a closed gate.
            ui.set_draft(NEW_TEXT.into());
            ui.invoke_change_draft(NEW_TEXT.into(), false);
            assert!(
                workspace
                    .borrow()
                    .as_ref()
                    .unwrap()
                    .state
                    .lock()
                    .unwrap()
                    .pending
                    .values()
                    .any(|draft| draft.text == NEW_TEXT)
            );
            let (drained, reached) = oneshot::channel();
            *idle.lock().unwrap() = Some(drained);
            ui.invoke_open_accounts();
            assert!(ui.get_accounts_open());
            ui.global::<Accounts>().invoke_add_account();
            assert!(ui.get_account_add_open());
            reached.await.unwrap();
            assert!(router.check_drafts().await);
            let while_add_open = open().try_draft(ROOM, None).unwrap();

            ui.global::<Accounts>().invoke_cancel_add();
            assert!(!ui.get_account_add_open());
            assert!(router.is_foreground(&original.activation));
            assert_eq!(ui.get_draft().as_str(), NEW_TEXT);
            assert!(router.check_drafts().await);
            let persisted = open().try_draft(ROOM, None).unwrap();

            // The old frame has not yet acknowledged the edit. Reopening Add
            // must still avoid queuing the same revision a second time.
            ui.global::<Accounts>().invoke_add_account();
            assert!(ui.get_account_add_open());
            ui.global::<Accounts>().invoke_cancel_add();
            assert!(!ui.get_account_add_open());
            assert!(router.check_drafts().await);
            assert_eq!(edits.load(Ordering::Relaxed), 1);

            assert!(router.stop(ExitMode::Save).await);
            assert!(task.await.unwrap().is_none());
            ui.hide().unwrap();
            assert_eq!(while_add_open, NEW_TEXT);
            assert_eq!(
                persisted, NEW_TEXT,
                "the last accepted edit must reach disk after cancelling Add"
            );
        })
        .await
        .unwrap();
    });
}
