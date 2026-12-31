use crate::{
    ManagedWorkspace, WorkspaceVisit, accept_workspace_foreground,
    account_runtime::{AccountKey, AccountRuntime, Activation, WorkerId},
    workspace_notification_events,
};

fn visits() -> [Activation; 3] {
    let mut registry = AccountRuntime::<(), ()>::default();
    let a = registry
        .reserve(
            AccountKey::new("https://a.example.invalid/mm", "viewer"),
            (),
        )
        .unwrap();
    let b = registry
        .reserve(
            AccountKey::new("https://b.example.invalid/mm", "viewer"),
            (),
        )
        .unwrap();
    registry.install(&a, ()).unwrap();
    registry.install(&b, ()).unwrap();
    let mut activate = |worker: &WorkerId| {
        let visit = registry.prepare_activation(worker).unwrap();
        assert_eq!(
            registry.commit_activation(&visit, || Ok::<_, ()>(Some(()))),
            Ok(Some(()))
        );
        visit
    };

    [activate(&a), activate(&b), activate(&a)]
}

#[test]
fn managed_alert_lifecycle_ignores_stale_and_duplicate_foreground_events() {
    let [first_a, visit_b, next_a] = visits();

    assert!(accept_workspace_foreground(None, Some(&first_a), true));
    assert!(accept_workspace_foreground(
        Some(&first_a),
        Some(&visit_b),
        true
    ));
    assert!(!accept_workspace_foreground(
        Some(&visit_b),
        Some(&first_a),
        false
    ));
    assert!(!accept_workspace_foreground(
        Some(&visit_b),
        Some(&visit_b),
        true
    ));
    assert!(!accept_workspace_foreground(Some(&visit_b), None, false));
    assert!(accept_workspace_foreground(
        Some(&visit_b),
        Some(&next_a),
        true
    ));
    assert!(!accept_workspace_foreground(
        Some(&next_a),
        Some(&first_a),
        false
    ));
    assert!(accept_workspace_foreground(Some(&next_a), None, true));
}

#[test]
fn managed_alert_lifecycle_binds_first_receiver_and_keeps_it_on_refusal() {
    let [first_a, visit_b, next_a] = visits();
    let workspace = |activation| ManagedWorkspace {
        foreground: WorkspaceVisit {
            activation,
            ports: Default::default(),
            remembered: None,
        },
        state: Default::default(),
    };
    let a = workspace(first_a.clone());
    let b = workspace(visit_b.clone());
    let returned = workspace(next_a.clone());

    let (a_sender, a_receiver) = tokio::sync::mpsc::channel(2);
    let mut a_port = Some(a_receiver);
    let (owner, receiver) = workspace_notification_events(Some(&a), |activation| {
        assert_eq!(activation, &first_a);
        a_port.take()
    })
    .expect("the first confirmed visit must receive its stream");
    assert!(std::ptr::eq(owner, &a));
    assert_eq!(receiver.max_capacity(), 2);
    assert!(workspace_notification_events(Some(&a), |_| a_port.take()).is_none());

    let (b_sender, b_receiver) = tokio::sync::mpsc::channel(3);
    let mut b_port = Some(b_receiver);
    assert!(!accept_workspace_foreground(
        Some(&first_a),
        Some(&visit_b),
        false
    ));
    assert!(a_sender.try_reserve().is_ok());
    assert!(b_port.is_some());
    assert!(!accept_workspace_foreground(
        Some(&first_a),
        Some(&first_a),
        true
    ));
    assert!(a_sender.try_reserve().is_ok());

    assert!(accept_workspace_foreground(
        Some(&first_a),
        Some(&visit_b),
        true
    ));
    let (_, second) = workspace_notification_events(Some(&b), |activation| {
        assert_eq!(activation, &visit_b);
        b_port.take()
    })
    .unwrap();
    drop(receiver);
    assert!(a_sender.is_closed());
    assert_eq!(second.max_capacity(), 3);

    let (returned_sender, returned_receiver) = tokio::sync::mpsc::channel(4);
    assert!(accept_workspace_foreground(
        Some(&visit_b),
        Some(&next_a),
        true
    ));
    let (_, final_receiver) = workspace_notification_events(Some(&returned), |activation| {
        assert_eq!(activation, &next_a);
        assert_ne!(activation, &first_a);
        Some(returned_receiver)
    })
    .unwrap();
    drop(second);
    assert!(b_sender.is_closed());
    assert!(returned_sender.try_reserve().is_ok());
    assert_eq!(final_receiver.max_capacity(), 4);
    assert!(workspace_notification_events(None, |_| panic!("no visit has no receiver")).is_none());
}
