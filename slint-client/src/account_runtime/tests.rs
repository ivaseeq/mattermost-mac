use super::*;
use std::{cell::Cell, rc::Rc};

fn account(server: &str) -> AccountKey {
    AccountKey::new(server, "same-user")
}

fn ready(
    runtime: &mut AccountRuntime<u64, &'static str>,
    key: AccountKey,
    name: &'static str,
) -> WorkerId {
    let worker = runtime.reserve(key, 1).unwrap();
    runtime.install(&worker, name).unwrap();
    worker
}

fn confirmed() -> Result<Option<()>, ()> {
    Ok(Some(()))
}

fn activate(runtime: &mut AccountRuntime<u64, &'static str>, worker: &WorkerId) -> Activation {
    let activation = runtime.prepare_activation(worker).unwrap();
    assert_eq!(
        runtime.commit_activation(&activation, confirmed),
        Ok(Some(()))
    );
    activation
}

#[test]
fn revisiting_an_account_reuses_its_worker_and_rejects_old_ui_work() {
    let mut runtime = AccountRuntime::default();
    let a_key = account("https://a.example");
    let a = ready(&mut runtime, a_key.clone(), "a");
    let b = ready(&mut runtime, account("https://b.example"), "b");
    let a_first = activate(&mut runtime, &a);
    let queued_a = runtime.activation_for(&a).unwrap().clone();
    assert_eq!(queued_a, a_first);
    assert_eq!(runtime.foreground(&queued_a), Some(&"a"));

    let b_visit = activate(&mut runtime, &b);
    assert_eq!(runtime.foreground(&b_visit), Some(&"b"));
    assert_eq!(runtime.foreground(&queued_a), None);
    assert_eq!(runtime.activation_for(&a), None);
    assert_eq!(runtime.worker(&a), Some(&"a")); // ACK or 401 still belongs to A.

    let a_again = runtime.ready_for(&a_key, &1).unwrap().clone();
    assert_eq!(a_again, a);
    let a_second = activate(&mut runtime, &a_again);
    assert_eq!(runtime.foreground(&a_second), Some(&"a"));
    assert_eq!(runtime.foreground(&queued_a), None);
    assert_eq!(runtime.foreground(&b_visit), None);
    assert_eq!(runtime.worker(&b), Some(&"b"));
}

#[test]
fn a_new_intent_or_cancel_rejects_a_held_activation_completion() {
    let mut runtime = AccountRuntime::default();
    let a = ready(&mut runtime, account("https://a.example"), "a");
    let b = runtime.reserve(account("https://b.example"), 1).unwrap();
    let active = activate(&mut runtime, &a);
    let waiting = runtime.prepare_activation(&b).unwrap();
    assert_eq!(
        runtime.commit_activation(&waiting, || -> Result<Option<()>, ()> {
            panic!("stale or unready activation wrote the selection")
        }),
        Ok(None)
    );
    assert_eq!(runtime.foreground(&active), Some(&"a"));

    let latest = runtime.prepare_activation(&a).unwrap();
    assert!(!runtime.activation_is_pending(&waiting));
    assert!(!runtime.cancel_activation(&waiting));
    runtime.install(&b, "b").unwrap();
    assert_eq!(
        runtime.commit_activation(&waiting, || -> Result<Option<()>, ()> {
            panic!("stale or unready activation wrote the selection")
        }),
        Ok(None)
    );
    assert!(runtime.cancel_activation(&latest));
    assert_eq!(
        runtime.commit_activation(&latest, || -> Result<Option<()>, ()> {
            panic!("stale or unready activation wrote the selection")
        }),
        Ok(None)
    );
    assert_eq!(runtime.foreground(&active), Some(&"a"));
}

#[derive(Debug)]
struct Writer(Rc<Cell<usize>>);

impl Writer {
    fn start(active: Rc<Cell<usize>>) -> Self {
        assert_eq!(active.replace(1), 0);
        Self(active)
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        assert_eq!(self.0.replace(0), 1);
    }
}

#[test]
fn credential_replacement_waits_for_explicit_writer_stop() {
    let mut runtime = AccountRuntime::default();
    let key = account("https://a.example");
    let writers = Rc::new(Cell::new(0));
    let old = runtime.reserve(key.clone(), 1).unwrap();
    let writer = Writer::start(Rc::clone(&writers));
    runtime.install(&old, "old controller").unwrap();
    let visit = runtime.prepare_activation(&old).unwrap();
    assert_eq!(runtime.commit_activation(&visit, confirmed), Ok(Some(())));
    assert_eq!(runtime.ready_for(&key, &2), None);
    assert_eq!(runtime.reserve(key.clone(), 2), Err(old.clone()));
    assert!(!runtime.confirm_stopped(&old));

    assert!(runtime.begin_retire(&old));
    assert!(!runtime.begin_retire(&old));
    assert_eq!(runtime.foreground(&visit), None);
    assert_eq!(runtime.worker(&old), Some(&"old controller"));
    assert_eq!(runtime.ready_for(&key, &1), None);
    assert_eq!(runtime.reserve(key.clone(), 2), Err(old.clone()));
    drop(writer);
    assert_eq!(runtime.reserve(key.clone(), 2), Err(old.clone()));
    assert!(runtime.confirm_stopped(&old));

    let next = runtime.reserve(key.clone(), 2).unwrap();
    let _writer = Writer::start(Rc::clone(&writers));
    assert_ne!(old, next);
    assert!(!runtime.begin_retire(&old));
    assert!(!runtime.confirm_stopped(&old));
    assert_eq!(runtime.worker(&old), None);
    runtime.install(&next, "new controller").unwrap();
    assert_eq!(runtime.ready_for(&key, &2), Some(&next));
}

#[test]
fn cancelled_start_keeps_its_slot_until_startup_has_settled() {
    let mut runtime = AccountRuntime::default();
    let key = account("https://a.example");
    let old = runtime.reserve(key.clone(), 1).unwrap();
    let pending = runtime.prepare_activation(&old).unwrap();
    assert!(runtime.begin_retire(&old));
    assert!(!runtime.activation_is_pending(&pending));
    assert!(runtime.prepare_activation(&old).is_none());
    assert_eq!(runtime.install(&old, "late startup"), Err("late startup"));
    assert_eq!(runtime.reserve(key.clone(), 2), Err(old.clone()));
    assert!(runtime.confirm_stopped(&old));

    let replacement = runtime.reserve(key, 2).unwrap();
    assert_eq!(runtime.install(&old, "stale startup"), Err("stale startup"));
    assert!(runtime.install(&replacement, "replacement").is_ok());
    assert_eq!(
        runtime.commit_activation(&pending, || -> Result<Option<()>, ()> {
            panic!("stale or unready activation wrote the selection")
        }),
        Ok(None)
    );
}

#[test]
fn cancel_before_confirmation_keeps_catalog_and_foreground_on_the_same_account() {
    let mut runtime = AccountRuntime::default();
    let a = ready(&mut runtime, account("https://a.example"), "a");
    let b = ready(&mut runtime, account("https://b.example"), "b");
    let active = activate(&mut runtime, &a);
    let persisted = Cell::new("a");
    let pending = runtime.prepare_activation(&b).unwrap();
    assert!(runtime.activation_is_pending(&pending));
    assert!(runtime.cancel_activation(&pending));

    assert_eq!(
        runtime.commit_activation(&pending, || {
            persisted.set("b");
            Ok::<_, ()>(Some("verified binding"))
        }),
        Ok(None)
    );
    assert_eq!(persisted.get(), "a");
    assert_eq!(runtime.foreground(&active), Some(&"a"));

    let next = runtime.prepare_activation(&b).unwrap();
    assert_eq!(
        runtime.commit_activation(&next, || {
            persisted.set("b");
            Ok::<_, ()>(Some("verified binding"))
        }),
        Ok(Some("verified binding"))
    );
    assert_eq!(persisted.get(), "b");
    assert_eq!(runtime.foreground(&next), Some(&"b"));
    assert!(!runtime.cancel_activation(&next));
}

#[test]
fn catalog_error_or_rejection_keeps_the_current_visit_and_consumes_the_ticket() {
    let mut runtime = AccountRuntime::default();
    let a = ready(&mut runtime, account("https://a.example"), "a");
    let b = ready(&mut runtime, account("https://b.example"), "b");
    let active = activate(&mut runtime, &a);

    for result in [Err("disk sync failed"), Ok(None::<()>)] {
        let pending = runtime.prepare_activation(&b).unwrap();
        assert_eq!(runtime.commit_activation(&pending, || result), result);
        assert!(!runtime.activation_is_pending(&pending));
        assert_eq!(runtime.foreground(&pending), None);
        assert_eq!(runtime.foreground(&active), Some(&"a"));
        assert_eq!(
            runtime.commit_activation(&pending, || -> Result<Option<()>, &str> {
                panic!("failed confirmation must not write again")
            }),
            Ok(None)
        );
    }
}
