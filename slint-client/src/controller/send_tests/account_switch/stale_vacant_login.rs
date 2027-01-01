use super::{
    Command, Event, FakeCatalog, ForegroundPorts, SAME_ROOM, Server, SharedProfile, WAIT,
    account_dispatch, credentials, session_handle, snapshot, store, visit,
};
use crate::controller::session_binding::Catalog;
use crate::draft_io::ExitMode;
use crate::{
    Accounts, ManagedAccounts, ManagedWorkspace, Postroom, apply_managed_event, login_form,
    shutdown,
};
use i_slint_backend_testing::mock_elapsed_time;
use slint::{ComponentHandle, Model, PhysicalSize};
use std::rc::Rc;
use std::time::Duration;

#[test]
fn late_expiry_catalog_publication_keeps_selected_b_and_a_draft() {
    crate::run_add_ui_test(WAIT * 6, async {
        const LAST_A: &str = "A's last accepted editor input before 401";
        const DRAFT_B: &str = "B's independent draft at the same room ID";
        let a = Server::start("late-vacant-a").await;
        let b = Server::start("late-vacant-b").await;
        let (a_handle, b_handle) = (session_handle(1, 1), session_handle(2, 1));
        let profile = SharedProfile::new(vec![
            (a_handle.clone(), credentials(&a)),
            (b_handle.clone(), credentials(&b)),
        ]);
        profile
            .scope(async {
                let a_disk = store(&a_handle, &a);
                store(&b_handle, &b)
                    .set_draft(SAME_ROOM, None, DRAFT_B)
                    .unwrap();
                let (dispatch, mut events, task) =
                    account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                        ForegroundPorts::default()
                    });
                let (a1, view) = visit(&dispatch, &mut events, None, &a_handle, &a).await;
                let ui = Postroom::new().unwrap();
                ui.window().set_size(PhysicalSize::new(640, 500));
                ui.show().unwrap();
                let list = Rc::new(ManagedAccounts::default());
                let runtime = tokio::runtime::Handle::current();
                let shutdown = shutdown::Shutdown::default();
                let mut workspace = None::<ManagedWorkspace>;
                #[cfg(target_os = "macos")]
                let file_drop = crate::media::FileDrop::new(
                    &ui,
                    &crate::Ui::default(),
                    &tokio::sync::mpsc::unbounded_channel().0,
                    &a1.ports.navigation,
                );
                login_form::wire_managed(&ui, &runtime, dispatch.clone(), list.login.clone());
                let render = |workspace: &mut Option<ManagedWorkspace>, event| {
                    apply_managed_event(
                        &ui,
                        &runtime,
                        &dispatch,
                        workspace,
                        &shutdown,
                        &list,
                        event,
                        #[cfg(target_os = "macos")]
                        &file_drop,
                    )
                };
                render(&mut workspace, Event::Foreground(Some(a1.clone())));
                let epoch = view.epoch;
                render(&mut workspace, Event::Snapshot(a1.activation.clone(), view));
                ui.invoke_change_draft(LAST_A.into(), false);
                let accepted = snapshot(&mut events, &a1, |view| view.draft.text == LAST_A).await;
                render(
                    &mut workspace,
                    Event::Snapshot(a1.activation.clone(), accepted),
                );

                let mut expiry = a.hold_next_directory_401();
                assert!(dispatch.foreground(&a1.activation, Command::Refresh(epoch)));
                expiry.arrived().await;
                expiry.release();
                loop {
                    let event = events.recv().await.unwrap();
                    let vacant = matches!(event, Event::Foreground(None));
                    render(&mut workspace, event);
                    if vacant {
                        break;
                    }
                }
                assert!(workspace.is_none() && !ui.get_signed_in());
                assert!(!dispatch.is_foreground(&a1.activation));
                assert!(FakeCatalog.index().unwrap().active.is_none());

                // Capture a completed result for the vacant revision, and delay
                // only its publication. The next selection uses the real dispatcher.
                let (older, rows) = list
                    .begin_refresh(&ui, &dispatch, None)
                    .unwrap()
                    .read()
                    .await;
                let vacant_revision = older.publication;
                assert!(rows.is_some());
                assert!(ui.get_login_catalog_pending());
                let _unexpected_a = a.hold_next_login();
                let _unexpected_b = b.hold_next_login();

                let (b1, view) = visit(&dispatch, &mut events, None, &b_handle, &b).await;
                render(&mut workspace, Event::Foreground(Some(b1.clone())));
                render(&mut workspace, Event::Snapshot(b1.activation.clone(), view));
                let controls = ui.global::<Accounts>();
                while controls.get_row_publication().is_empty() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    mock_elapsed_time(Duration::from_millis(32));
                }
                let publication = controls.get_row_publication();
                assert!(publication.as_str().parse::<u64>().unwrap() > vacant_revision);
                let selected = FakeCatalog.index().unwrap();
                assert_eq!(selected.active.as_ref(), Some(&b_handle));

                list.publish_refresh(&ui, &dispatch, older, rows);
                mock_elapsed_time(Duration::from_millis(32));
                assert_eq!(controls.get_row_publication(), publication);
                assert!(
                    controls
                        .get_rows()
                        .iter()
                        .any(|row| row.active && row.server.as_str() == b.origin)
                );
                assert!(
                    ui.get_signed_in()
                        && !ui.get_login_catalog_pending()
                        && !ui.get_login_catalog_retry()
                );
                assert!(!list.login.borrow().has_attempt());
                assert!(dispatch.is_foreground(&b1.activation));
                assert_eq!(ui.get_server_address().as_str(), b.origin);
                assert_eq!(ui.get_draft().as_str(), DRAFT_B);
                let after = FakeCatalog.index().unwrap();
                assert_eq!(after.active, selected.active);
                assert_eq!(after.active_revision, selected.active_revision);

                assert!(dispatch.stop(ExitMode::Save).await);
                assert!(task.await.unwrap().is_none());
                assert_eq!(a_disk.try_draft(SAME_ROOM, None).unwrap(), LAST_A);
                assert_eq!(
                    store(&b_handle, &b).try_draft(SAME_ROOM, None).unwrap(),
                    DRAFT_B
                );
                assert!(
                    a.state.lock().unwrap().next_login.take().is_some(),
                    "A must not auto-login"
                );
                assert!(
                    b.state.lock().unwrap().next_login.take().is_some(),
                    "B must use the saved session"
                );
                ui.hide().unwrap();
            })
            .await;
        a.finish_and_assert_posts(&[]).await;
        b.finish_and_assert_posts(&[]).await;
    });
}
