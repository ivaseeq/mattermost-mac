use super::*;
use crate::{Postroom, login_form};
use i_slint_backend_testing::{init_integration_test_with_mock_time, mock_elapsed_time};
use slint::{ComponentHandle, PhysicalSize};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

#[test]
fn verified_add_from_another_port_or_base_path_keeps_a_and_never_records_b() {
    init_integration_test_with_mock_time();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    let handle = runtime.handle().clone();
    let complete = Rc::new(Cell::new(false));
    let finished = complete.clone();
    slint::spawn_local(async move {
        timeout(WAIT * 4, exercise(&handle))
            .await
            .expect("installation mismatch scenario timed out");
        finished.set(true);
        slint::quit_event_loop().unwrap();
    })
    .unwrap();
    slint::run_event_loop_until_quit().unwrap();
    assert!(complete.get());
}

async fn exercise(runtime: &tokio::runtime::Handle) {
    const LAST_A: &str = "A's saved text before a mismatched Add";
    let a = Server::start("installation-a-token").await;
    let b = Server::start("installation-b-token").await;
    let (a_handle, b_handle) = (session_handle(1, 1), session_handle(2, 1));
    let profile = SharedProfile::new(vec![(a_handle.clone(), credentials(&a))]);
    profile.allow_manual_login(b_handle.clone(), credentials(&b));

    profile
        .scope(async {
            let (dispatch, mut events, task) =
                account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                    ForegroundPorts::default()
                });
            let (current, view) = visit(&dispatch, &mut events, None, &a_handle, &a).await;
            assert!(dispatch.foreground(
                &current.activation,
                Command::Edit(view.epoch, room(), edit(&view, LAST_A)),
            ));
            assert!(dispatch.check_drafts().await);
            let before = FakeCatalog.index().unwrap();
            assert_eq!(before.active.as_ref(), Some(&a_handle));

            let ui = Postroom::new().unwrap();
            ui.window().set_size(PhysicalSize::new(640, 500));
            ui.show().unwrap();
            ui.set_signed_in(true);
            ui.set_server_address(a.origin.clone().into());
            ui.set_draft(LAST_A.into());
            mock_elapsed_time(Duration::from_millis(32));
            ui.invoke_open_accounts();
            let form = Rc::new(RefCell::new(login_form::ManagedForm::default()));
            assert!(form.borrow_mut().open_add(
                &ui,
                &dispatch,
                current.activation.clone(),
                a_handle.clone(),
                before.active_revision,
                |_, _| panic!("a mismatched installation must not freeze A"),
            ));
            assert!(ui.get_account_add_open());

            // Authenticate against the same B fixture for both cases. In one case
            // only the port differs and in the other only the installation path.
            for submitted in [a.origin.clone(), format!("{}neighbor", b.origin)] {
                login_form::execute_add_at_fixture_installation(
                    &ui,
                    runtime,
                    &dispatch,
                    &form,
                    submitted,
                    b.origin.clone(),
                    b.token.into(),
                );
                while form.borrow().has_attempt() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    mock_elapsed_time(Duration::from_millis(32));
                }
                assert_eq!(
                    ui.get_account_add_error().as_str(),
                    "The sign-in selection changed. Try again."
                );
                assert!(ui.get_account_add_open());
                assert!(dispatch.is_foreground(&current.activation));
                assert_eq!(ui.get_server_address().as_str(), a.origin);
                assert_eq!(ui.get_draft().as_str(), LAST_A);
                assert_eq!(
                    store(&a_handle, &a).try_draft(SAME_ROOM, None).unwrap(),
                    LAST_A
                );
                let after = FakeCatalog.index().unwrap();
                assert_eq!(after.active, before.active);
                assert_eq!(after.active_revision, before.active_revision);
                assert_eq!(after.profiles, before.profiles);
                assert!(FakeCatalog.load(&b_handle).unwrap().is_none());
            }

            form.borrow_mut().cancel_add(&ui);
            a.begin_quit_drain();
            b.begin_quit_drain();
            assert!(dispatch.stop(ExitMode::Save).await);
            assert!(task.await.unwrap().is_none());
            ui.hide().unwrap();
        })
        .await;
    a.finish_and_assert_posts(&[]).await;
    b.finish_and_assert_posts(&[]).await;
}
