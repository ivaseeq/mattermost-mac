use super::*;
use crate::{
    Accounts, AddOffer, ManagedAccounts, ManagedWorkspace, Postroom, Snapshot,
    draft_io::DraftWriter, wire_managed_add, workspace::Selection as WorkspaceSelection,
};
use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
use slint::ComponentHandle;
use std::{cell::RefCell, rc::Rc};

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered account controls"]
fn add_cancel_persists_the_last_edit_accepted_before_the_form() {
    crate::run_add_ui_test(WAIT * 3, async {
        const SERVER: &str = "http://127.0.0.1:8123/";
        const USER: &str = "synthetic-a";
        const ROOM: &str = "room";
        const NEW_TEXT: &str = "Last input before opening Add";
        let profile = tempfile::tempdir().unwrap();
        let open = || local_state::LocalState::open_at(profile.path(), SERVER, USER).unwrap();
        let mut store = open();
        store.set_draft(ROOM, None, "Saved before Add").unwrap();
        let writer = DraftWriter::start(store, || panic!("fixture draft write failed")).unwrap();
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
        let (attempts, mut cancellations) = mpsc::unbounded_channel();
        let worker = tokio::spawn(async move {
            while let Some(command) = worker_input.recv().await {
                match command {
                    WorkerCommand::Activate(_, _, reply) => reply.send(true).unwrap(),
                    WorkerCommand::Foreground(_, Command::Edit(_, key, draft)) => {
                        delivered.fetch_add(1, Ordering::Relaxed);
                        assert!(writer.edit(key, draft));
                    }
                    WorkerCommand::Foreground(
                        _,
                        Command::CancelPendingNavigation {
                            epoch,
                            intent,
                            reply,
                        },
                    ) => {
                        assert_eq!(delivered.load(Ordering::Relaxed), 1);
                        attempts.send((epoch, intent, reply)).unwrap();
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
        ui.window().set_size(slint::PhysicalSize::new(640, 500));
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
            &tokio::runtime::Handle::current(),
            &router,
            original.clone().into(),
            accounts.login.borrow().add_gate(),
            #[cfg(target_os = "macos")]
            &file_drop,
        )
        .unwrap();
        let confirmed = Arc::new(Snapshot {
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
        });
        active.render(
            &ui,
            &router,
            &original.activation,
            Arc::new(Snapshot {
                signed_in: true,
                epoch: 1,
                ..Default::default()
            }),
        );
        let workspace = Rc::new(RefCell::new(Some(active)));
        wire_managed_add(
            &ui,
            &tokio::runtime::Handle::current(),
            router.clone(),
            workspace.clone(),
            accounts.clone(),
        );
        accounts.add_offer.replace(Some(AddOffer {
            source: original.activation.clone(),
            scope: router.exit_scope(Some(&original.activation)).unwrap(),
            handle: selected,
            revision: 1,
        }));
        ui.global::<Accounts>().set_can_add(true);
        mock_elapsed_time(Duration::from_millis(32));

        let navigation = original.ports.navigation.clone();
        let gate = accounts.login.borrow().add_gate();
        let settled = |epoch, intent| Snapshot {
            signed_in: true,
            server: SERVER.into(),
            epoch,
            intent,
            selection: WorkspaceSelection {
                room: Some(ROOM.into()),
                ..Default::default()
            },
            draft: crate::workspace::Draft {
                text: "Saved before Add".into(),
                edit: 0,
            },
            ..Default::default()
        };

        ui.invoke_open_accounts();
        assert!(ui.get_accounts_open());
        let add_button = || {
            ElementHandle::find_by_accessible_label(&ui, "Add account")
                .find(|item| item.accessible_role() == Some(AccessibleRole::Button))
                .expect("Accounts has an Add button")
        };
        let recovering_intent = navigation.load(Ordering::Acquire);
        assert!(ui.get_signed_in() && !ui.get_busy());
        assert_eq!(add_button().accessible_enabled(), Some(false));
        add_button().invoke_accessible_default_action();
        ui.global::<Accounts>().invoke_add_account();
        assert_eq!(navigation.load(Ordering::Acquire), recovering_intent);
        assert!(!gate.load(Ordering::Acquire));
        assert!(!ui.get_account_add_open());
        assert!(cancellations.try_recv().is_err());

        // Release the confirmed frame only after both early click paths.
        workspace
            .borrow()
            .as_ref()
            .unwrap()
            .render(&ui, &router, &original.activation, confirmed);
        assert_eq!(add_button().accessible_enabled(), Some(true));
        assert_eq!(ui.get_selected_room().as_str(), ROOM);

        // Pause the only worker until the real input and Add callbacks have
        // both returned. The regular edit relay cannot forward the edit first.
        let (paused, pause_ready) = oneshot::channel();
        let (resume, paused_worker) = std::sync::mpsc::channel();
        tokio::spawn(async move {
            paused.send(()).unwrap();
            paused_worker.recv().unwrap();
        });
        pause_ready.await.unwrap();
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
        let old_intent = crate::next_navigation(&navigation);
        add_button().invoke_accessible_default_action();
        resume.send(()).unwrap();
        let (epoch, intent, reply) = cancellations.recv().await.unwrap();
        assert_eq!(intent, old_intent + 1);
        assert!(gate.load(Ordering::Acquire));
        assert!(
            !ui.get_account_add_open(),
            "wait for the controller acknowledgement"
        );
        ui.invoke_select_room("other room".into());
        ui.invoke_open_thread("other root".into());
        let (search, mut search_receiver) = mpsc::unbounded_channel();
        crate::open_action_result(
            &ui,
            &workspace.borrow().as_ref().unwrap().state,
            &search,
            &navigation,
            "other result".into(),
        );
        assert!(search_receiver.try_recv().is_err());
        assert_eq!(navigation.load(Ordering::Acquire), intent);
        assert!(reply.send(Some(settled(epoch, intent))).is_ok());
        crate::wait_for_add_form(&ui).await;
        assert!(router.check_drafts().await);
        let while_add_open = open().try_draft(ROOM, None).unwrap();

        ui.global::<Accounts>().invoke_cancel_add();
        assert!(!ui.get_account_add_open());
        assert!(router.is_foreground(&original.activation));
        assert_eq!(ui.get_draft().as_str(), NEW_TEXT);
        assert!(router.check_drafts().await);
        let persisted = open().try_draft(ROOM, None).unwrap();

        for accepted in [false, true] {
            ui.global::<Accounts>().invoke_add_account();
            let (epoch, intent, reply) = cancellations.recv().await.unwrap();
            assert!(gate.load(Ordering::Acquire));
            assert!(!ui.get_account_add_open());
            if accepted {
                // A newer intent superseded this confirmation after the
                // worker prepared its reply.
                assert_eq!(crate::next_navigation(&navigation), intent + 1);
            }
            assert!(reply.send(accepted.then(|| settled(epoch, intent))).is_ok());
            while gate.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert!(!ui.get_account_add_open());
            assert!(router.is_foreground(&original.activation));
            assert_eq!(ui.get_draft().as_str(), NEW_TEXT);
        }

        // A route that settled before cancellation is the route Add and
        // Back must both use. The earlier edit still belongs to ROOM.
        const LANDED: &str = "route settled before Add";
        ui.global::<Accounts>().invoke_add_account();
        let (epoch, intent, reply) = cancellations.recv().await.unwrap();
        let mut landed = settled(epoch, intent);
        landed.selection.room = Some(LANDED.into());
        landed.draft = Default::default();
        assert!(reply.send(Some(landed)).is_ok());
        crate::wait_for_add_form(&ui).await;
        assert!(ui.get_account_add_open());
        assert_eq!(ui.get_selected_room().as_str(), LANDED);
        ui.global::<Accounts>().invoke_cancel_add();
        assert!(!ui.get_account_add_open());
        assert_eq!(ui.get_selected_room().as_str(), LANDED);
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
    });
}
