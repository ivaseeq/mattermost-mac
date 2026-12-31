use super::*;
use crate::{
    Accounts, ManagedAccounts, ManagedWorkspace, Postroom, apply_managed_event, login_form,
    shutdown, wire_managed_switch,
};
use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
use slint::{ComponentHandle, PhysicalSize, platform::WindowEvent};
use std::{cell::RefCell, rc::Rc};

#[test]
#[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered account controls"]
fn reconnect_accounts_button_switches_without_restoring_source_history() {
    crate::run_add_ui_test(WAIT * 6, async {
        let a = Server::start_named("reconnect-accounts-a", "alpha").await;
        let b = Server::start_named("reconnect-accounts-b", "beta").await;
        let (mut cut, failed_history) = a.cut_feed_and_fail_history();
        let (a_handle, b_handle) = (session_handle(1, 1), session_handle(2, 1));
        let profile = SharedProfile::new(vec![
            (a_handle.clone(), credentials(&a)),
            (b_handle.clone(), credentials(&b)),
        ]);
        profile
            .scope(async {
                store(&a_handle, &a)
                    .set_draft(SAME_ROOM, None, ORIGINAL)
                    .unwrap();
                store(&b_handle, &b)
                    .set_draft(SAME_ROOM, None, B_DRAFT)
                    .unwrap();
                let (dispatch, mut events, task) =
                    account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                        ForegroundPorts::default()
                    });
                let (a1, view) = visit(&dispatch, &mut events, None, &a_handle, &a).await;
                let ui = Postroom::new().unwrap();
                slint::select_bundled_translation("en").unwrap();
                ui.window().set_size(PhysicalSize::new(640, 500));
                ui.show().unwrap();
                ui.window()
                    .dispatch_event(WindowEvent::WindowActiveChanged(true));
                let runtime = tokio::runtime::Handle::current();
                let list = Rc::new(ManagedAccounts::default());
                let workspace = Rc::new(RefCell::new(None::<ManagedWorkspace>));
                let shutdown = shutdown::Shutdown::default();
                #[cfg(target_os = "macos")]
                let file_drop = crate::media::FileDrop::new(
                    &ui,
                    &crate::Ui::default(),
                    &mpsc::unbounded_channel().0,
                    &a1.ports.navigation,
                );
                login_form::wire_managed(&ui, &runtime, dispatch.clone(), list.login.clone());
                wire_managed_switch(&ui, dispatch.clone(), workspace.clone(), list.clone());
                let render = |event| {
                    assert!(
                        !matches!(&event, Event::Failed(_)),
                        "Accounts switch failed"
                    );
                    apply_managed_event(
                        &ui,
                        &runtime,
                        &dispatch,
                        &mut workspace.borrow_mut(),
                        &shutdown,
                        &list,
                        event,
                        #[cfg(target_os = "macos")]
                        &file_drop,
                    );
                };
                render(Event::Foreground(Some(a1.clone())));
                render(Event::Snapshot(a1.activation.clone(), view));
                let mut pump = async |reason: &str, ready: &dyn Fn() -> bool| {
                    timeout(WAIT, async {
                        loop {
                            while let Ok(event) = events.try_recv() {
                                render(event);
                            }
                            mock_elapsed_time(Duration::from_millis(32));
                            if ready() {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                    })
                    .await
                    .unwrap_or_else(|_| panic!("timed out waiting for {reason}"));
                };
                cut.arrived().await;
                pump("A's confirmed editor and verified Accounts", &|| {
                    ui.get_status_text().as_str() == "Connected"
                        && ui.get_selected_room().as_str() == SAME_ROOM
                        && ui.get_draft().as_str() == ORIGINAL
                        && !ui.global::<Accounts>().get_busy()
                })
                .await;
                assert!(!ui.get_accounts_open());
                cut.release();
                failed_history.await.unwrap();
                pump("A's local editor after history transport failure", &|| {
                    ui.get_workspace_withheld()
                        && ui.get_local_draft().as_str() == ORIGINAL
                        && !ui.get_error_text().is_empty()
                })
                .await;
                assert!(dispatch.is_foreground(&a1.activation));
                assert!(!ui.get_channel_readable());
                assert!(!ui.get_notification_thread_readable());
                assert!(a1.ports.visibility.lock().unwrap().is_none());
                assert!(a1.ports.slot.lock().unwrap().is_none());

                let input = ElementHandle::find_by_accessible_label(&ui, "Message")
                    .find(|element| {
                        element.accessible_role() == Some(AccessibleRole::TextInput)
                            && element
                                .accessible_id()
                                .is_some_and(|id| id.as_str() == "channel-draft-editor")
                    })
                    .expect("visible reconnect editor");
                input.set_accessible_value(A_NEWER);
                assert_eq!(ui.get_local_draft().as_str(), A_NEWER);

                let button = ElementHandle::find_by_accessible_label(&ui, "Accounts")
                    .find(|element| element.accessible_role() == Some(AccessibleRole::Button))
                    .expect("visible reconnect Accounts button");
                assert_eq!(button.accessible_enabled(), Some(true));
                button.invoke_accessible_default_action();
                mock_elapsed_time(Duration::from_millis(32));
                assert!(ui.get_accounts_open());
                assert_eq!(ui.get_local_draft().as_str(), A_NEWER);
                let manager = ElementHandle::find_by_accessible_label(&ui, "Accounts")
                    .find(|element| element.accessible_role() == Some(AccessibleRole::Groupbox))
                    .expect("rendered Accounts group");
                let press = |label: &str| {
                    let action = manager
                        .query_descendants()
                        .match_accessible_label(label)
                        .find_all()
                        .into_iter()
                        .find(|element| element.accessible_role() == Some(AccessibleRole::Button))
                        .unwrap_or_else(|| panic!("missing Accounts control {label}"));
                    assert_eq!(action.accessible_enabled(), Some(true), "{label}");
                    action.invoke_accessible_default_action();
                    mock_elapsed_time(Duration::from_millis(32));
                };
                press(&format!("beta · @beta · {}", b.origin));
                press("Switch");
                pump("B after switching from offline A", &|| {
                    ui.get_server_address().as_str() == b.origin
                        && ui.get_selected_room().as_str() == SAME_ROOM
                        && ui.get_draft().as_str() == B_DRAFT
                })
                .await;
                assert!(!dispatch.is_foreground(&a1.activation));
                assert_eq!(
                    FakeCatalog.index().unwrap().active.as_ref(),
                    Some(&b_handle)
                );
                assert!(!ui.get_workspace_withheld());
                assert!(ui.get_local_draft().is_empty());
                assert!(dispatch.stop(ExitMode::Save).await);
                assert!(task.await.unwrap().is_none());
                assert_eq!(
                    store(&a_handle, &a).try_draft(SAME_ROOM, None).unwrap(),
                    A_NEWER
                );
                assert_eq!(
                    store(&b_handle, &b).try_draft(SAME_ROOM, None).unwrap(),
                    B_DRAFT
                );
                ui.hide().unwrap();
            })
            .await;
        a.finish_and_assert_posts(&[]).await;
        b.finish_and_assert_posts(&[]).await;
    });
}
