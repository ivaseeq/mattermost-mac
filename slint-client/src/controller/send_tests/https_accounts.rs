use super::{
    Command, Snapshot, WAIT,
    credentials::{FakeCatalog, SharedProfile},
    session_handle, timeout,
};
use crate::{
    account_dispatch::{self, Event, Foreground, Handle, Selection},
    controller::{runtime::ForegroundPorts, session_binding::Catalog},
    draft_io::ExitMode,
    startup_handoff_ready, startup_handoff_selection,
    workspace::{Destination, Draft},
};
use local_state::{SavedSession, SessionHandle};
use mm_client::Client;
use tokio::sync::mpsc;

#[path = "https_accounts/add_callbacks.rs"]
mod add_callbacks;
#[path = "https_accounts/mfa_cancel.rs"]
mod mfa_cancel;
#[path = "https_accounts/startup_handoff.rs"]
mod startup_handoff;

fn run_https_fixture(mode: &str) {
    let result = std::process::Command::new("python3")
        .args([
            "-I",
            "-c",
            include_str!("../../../e2e/https_startup_gate.py"),
        ])
        .arg(std::env::current_exe().expect("Postroom test executable"))
        .args(["--mode", mode])
        .output()
        .expect("start the loopback TLS fixture with python3");
    assert!(
        result.status.success(),
        "TLS fixture exited with {}\n{}{}",
        result.status,
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr),
    );
    if mode == "same-dns-https" {
        for line in String::from_utf8_lossy(&result.stderr)
            .lines()
            .filter(|line| {
                matches!(
                    *line,
                    "D01_ACCOUNTS_REFRESH_HELD_OLD_STOP_READY"
                        | "D01_ACCOUNTS_REFRESH_PUBLISHED_BEFORE_STOP"
                )
            })
        {
            eprintln!("{line}");
        }
    }
}

#[tokio::test]
#[ignore = "starts a loopback TLS fixture using Python and OpenSSL"]
async fn https_transport_and_dispatch_preserve_two_drafts_on_one_installation() {
    let Some(trust) = std::env::var_os("POSTROOM_TEST_TLS_TRUST") else {
        run_https_fixture("dispatch");
        return;
    };
    let trust = trust.to_str().expect("TLS fixture trust case");
    assert!(matches!(trust, "trusted" | "untrusted"));
    let server = std::env::var("POSTROOM_TEST_HTTPS_INSTALLATION")
        .expect("TLS fixture installation for the child probe");
    let address = mm_client::Client::browser_workspace(&server).unwrap();
    assert_eq!(address.as_str(), server);
    assert_eq!(address.scheme(), "https");
    assert_eq!(address.host_str(), Some("localhost"));
    assert!(address.port().is_some_and(|port| port >= 1024));
    assert_eq!(address.path(), "/mattermost");

    let a = mm_client::Client::resume_saved(&server, "fixture-a", "a", false).await;
    if trust == "untrusted" {
        assert!(matches!(a, Err(mm_client::Error::Transport)));
        return;
    }
    let a = a.unwrap();
    assert_eq!(a.me().id, "a");
    let view = Snapshot {
        server: a.server().into(),
        signed_in: true,
        resumed_remembered: Some(session_handle(1, 1)),
        ..Snapshot::default()
    };
    // Transport eligibility alone cannot select a saved generation.
    assert!(startup_handoff_ready(&view, false));
    assert!(startup_handoff_selection(&view, false).await.is_err());

    assert_eq!(a.teams().await.unwrap()[0].id, "team-a");
    let b_login = mm_client::Client::login(&server, "bob", "fixture-password-b")
        .await
        .unwrap();
    assert_eq!(b_login.server(), a.server());
    assert_eq!(b_login.me().id, "b");
    assert!(b_login.is_login_session());
    let b = mm_client::Client::resume_saved(&server, b_login.token(), "b", true)
        .await
        .unwrap();
    assert_eq!(b.teams().await.unwrap()[0].id, "team-b");
    assert!(matches!(
        mm_client::Client::resume_saved(&server, b.token(), "a", true).await,
        Err(mm_client::Error::InvalidResponse)
    ));
    let returned = mm_client::Client::resume_saved(&server, a.token(), "a", false)
        .await
        .unwrap();
    assert_eq!(returned.me().id, "a");
    assert_eq!(returned.teams().await.unwrap()[0].id, "team-a");
    exercise_dispatch(&a, &b).await;
}

const ROOM: &str = "shared-room";

async fn exercise_dispatch(a: &Client, b: &Client) {
    let a_handle = session_handle(1, 1);
    let b_handle = session_handle(2, 1);
    let saved = |client: &Client| SavedSession {
        server: client.server().into(),
        user_id: client.me().id.clone(),
        token: client.token().into(),
        login_session: client.is_login_session(),
    };
    let profile = SharedProfile::new(vec![
        (a_handle.clone(), saved(a)),
        (b_handle.clone(), saved(b)),
    ]);
    profile
        .scope(async {
            let (dispatch, mut events, task) =
                account_dispatch::spawn(account_dispatch::verify_remembered, |_| {
                    ForegroundPorts::default()
                });
            let (a1, a_view) = visit(&dispatch, &mut events, None, &a_handle, a).await;
            assert!(a_view.draft.text.is_empty());
            assert!(dispatch.foreground(&a1.activation, edit(&a_view, "draft A")));

            let (b1, b_view) = visit(&dispatch, &mut events, Some(&a1), &b_handle, b).await;
            assert_ne!(b1.activation.worker_id(), a1.activation.worker_id());
            assert!(b_view.draft.text.is_empty());
            assert!(!dispatch.foreground(&a1.activation, edit(&a_view, "late edit A")));
            assert!(dispatch.foreground(&b1.activation, edit(&b_view, "draft B")));

            let (a2, returned) = visit(&dispatch, &mut events, Some(&b1), &a_handle, a).await;
            assert_eq!(a2.activation.worker_id(), a1.activation.worker_id());
            assert_ne!(a2.activation, a1.activation);
            assert_eq!(returned.draft.text, "draft A");
            assert!(!dispatch.foreground(&b1.activation, edit(&b_view, "late edit B")));

            assert!(timeout(WAIT, dispatch.stop(ExitMode::Save)).await.unwrap());
            assert!(timeout(WAIT, task).await.unwrap().unwrap().is_none());
            for (handle, client, expected) in [(&a_handle, a, "draft A"), (&b_handle, b, "draft B")]
            {
                let store = FakeCatalog
                    .open_local_state(handle, client.server(), &client.me().id)
                    .unwrap()
                    .unwrap();
                assert_eq!(store.try_draft(ROOM, None).unwrap(), expected);
                assert!(store.pending_sends().unwrap().is_empty());
            }
        })
        .await;
}

fn edit(view: &Snapshot, text: &str) -> Command {
    Command::Edit(
        view.epoch,
        Destination {
            room: ROOM.into(),
            root: None,
        },
        Draft {
            edit: view.draft.edit + 1,
            text: text.into(),
        },
    )
}

async fn visit(
    dispatch: &Handle,
    events: &mut mpsc::UnboundedReceiver<Event>,
    source: Option<&Foreground>,
    target: &SessionHandle,
    client: &Client,
) -> (Foreground, std::sync::Arc<Snapshot>) {
    let index = FakeCatalog.index().unwrap();
    assert_eq!(index.active.as_ref(), source.map(|visit| &visit.handle));
    assert!(
        dispatch
            .switch(Selection {
                target: target.clone(),
                expected: index.active,
                revision: index.active_revision,
                foreground: source.map(|visit| visit.activation.clone()),
            })
            .is_some()
    );

    timeout(WAIT, async {
        let mut foreground = None::<Foreground>;
        loop {
            match events.recv().await.expect("dispatcher closed") {
                Event::Foreground(Some(active)) => {
                    assert_eq!(&active.handle, target);
                    assert!(dispatch.is_foreground(&active.activation));
                    let current = FakeCatalog.index().unwrap();
                    assert_eq!(current.active.as_ref(), Some(target));
                    assert_eq!(current.active_revision, index.active_revision + 1);
                    foreground = Some(active);
                }
                Event::Snapshot(activation, view)
                    if foreground.as_ref().is_some_and(|active| {
                        active.activation == activation
                            && view.signed_in
                            && !view.busy
                            && view.selection.room.as_deref() == Some(ROOM)
                    }) =>
                {
                    let active = foreground.unwrap();
                    assert_eq!(view.server, client.server());
                    {
                        let slot = active.ports.slot.lock().unwrap();
                        let (verified, epoch) = slot.as_ref().expect("verified foreground client");
                        assert_eq!(verified.me().id, client.me().id);
                        assert_eq!(*epoch, view.epoch);
                    }
                    return (active, view);
                }
                Event::SessionOnly(_) => panic!("verified switch became session-only"),
                Event::Failed(error) => panic!("verified switch failed: {error}"),
                _ => {}
            }
        }
    })
    .await
    .expect("HTTPS foreground snapshot timed out")
}
