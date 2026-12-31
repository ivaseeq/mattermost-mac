use super::*;
use std::cell::{Cell, RefCell};

const SERVER: &str = "https://fixture.example/chat";

fn handle(number: u8) -> SessionHandle {
    serde_json::from_value(serde_json::json!({
        "account": format!("{number:064x}"),
        "generation": format!("{number:064x}"),
    }))
    .unwrap()
}

fn saved(user: &str) -> SavedSession {
    SavedSession {
        server: SERVER.into(),
        user_id: user.into(),
        token: format!("fixture-{user}"),
        login_session: user == "a",
    }
}

#[derive(Default)]
struct Fake {
    active: RefCell<Option<SessionHandle>>,
    revision: Cell<u64>,
    cleared: RefCell<Option<(String, SessionHandle)>>,
    fail_clear_sync: Cell<bool>,
    profiles: RefCell<Vec<SessionHandle>>,
    events: RefCell<Vec<String>>,
    load_returns_missing: Cell<bool>,
    load_error: RefCell<Option<Error>>,
    switch_while_loading: Cell<bool>,
    migration_error: RefCell<Option<Error>>,
    remember_error: RefCell<Option<Error>>,
    write_denied: Cell<bool>,
    temporary_error: RefCell<Option<Error>>,
}

impl Fake {
    fn log(&self, event: &str) {
        self.events.borrow_mut().push(event.into());
    }

    fn set_profiles(&self, active: Option<SessionHandle>) {
        *self.active.borrow_mut() = active;
        *self.profiles.borrow_mut() = vec![handle(1), handle(2)];
    }

    fn user(requested: &SessionHandle) -> &'static str {
        if requested.account_key() == handle(1).account_key() {
            "a"
        } else {
            "b"
        }
    }
}

impl Catalog for Fake {
    type Temporary = String;
    type Store = String;

    fn migrate_legacy(&self) -> Result<()> {
        self.log("migrate");
        self.migration_error.borrow_mut().take().map_or(Ok(()), Err)
    }

    fn index(&self) -> Result<SessionIndex> {
        self.log("index");
        Ok(SessionIndex {
            active: self.active.borrow().clone(),
            active_revision: self.revision.get(),
            profiles: self.profiles.borrow().clone(),
        })
    }

    fn load(&self, requested: &SessionHandle) -> Result<Option<SavedSession>> {
        let user = Self::user(requested);
        self.log(&format!("load:{user}"));
        if let Some(error) = self.load_error.borrow_mut().take() {
            return Err(error);
        }
        if self.switch_while_loading.get() {
            *self.active.borrow_mut() = Some(handle(2));
        }
        Ok((!self.load_returns_missing.get()).then(|| saved(user)))
    }

    fn remember_manual_login(&self, session: &SavedSession) -> Result<Option<SessionHandle>> {
        self.migrate_legacy()?;
        self.log(&format!("remember:{}", session.user_id));
        self.remember_error
            .borrow_mut()
            .take()
            .map_or_else(|| Ok((!self.write_denied.get()).then(|| handle(1))), Err)
    }

    fn begin_session_only(
        &self,
        server: &str,
        user: &str,
        replace: Option<&SessionHandle>,
    ) -> Result<Self::Temporary> {
        assert_eq!(server, SERVER);
        self.log(&format!(
            "temporary:{user}:{}",
            replace.map_or("-", Self::user)
        ));
        if let Some(error) = self.temporary_error.borrow_mut().take() {
            return Err(error);
        }
        if let Some(replaced) = replace {
            let current = self
                .profiles
                .borrow()
                .iter()
                .find(|saved| Self::user(saved) == user)
                .cloned();
            if current.as_ref() != Some(replaced) {
                return Err(Error::SessionScopeConflict {
                    remembered: current,
                });
            }
            self.profiles
                .borrow_mut()
                .retain(|handle| handle != replaced);
            if self.active.borrow().as_ref() == Some(replaced) {
                self.active.replace(None);
                self.revision.set(self.revision.get() + 1);
                self.cleared.replace(None);
            }
        }
        Ok(user.to_owned())
    }

    fn set_active(&self, requested: &SessionHandle) -> Result<bool> {
        self.log(&format!("select:{}", Self::user(requested)));
        if !self.profiles.borrow().contains(requested) {
            return Ok(false);
        }
        *self.active.borrow_mut() = Some(requested.clone());
        self.revision.set(self.revision.get() + 1);
        self.cleared.replace(None);
        Ok(true)
    }

    fn clear_active_if(
        &self,
        binding: &String,
        expected: Option<&SessionHandle>,
        revision: u64,
    ) -> Result<bool> {
        self.log(&format!("clear:{binding}"));
        if self
            .cleared
            .borrow()
            .as_ref()
            .is_some_and(|(owner, previous)| owner == binding && Some(previous) == expected)
            && revision.checked_add(1) == Some(self.revision.get())
        {
            return Ok(true);
        }
        if self.active.borrow().as_ref() != expected || self.revision.get() != revision {
            return Ok(false);
        }
        if let Some(previous) = self.active.replace(None) {
            self.revision.set(revision + 1);
            self.cleared.replace(Some((binding.clone(), previous)));
            if self.fail_clear_sync.replace(false) {
                return Err(std::io::Error::other("fixture sync failed after clearing").into());
            }
        }
        Ok(true)
    }

    fn open_local_state(
        &self,
        requested: &SessionHandle,
        server: &str,
        user: &str,
    ) -> Result<Option<Self::Store>> {
        assert_eq!(server, SERVER);
        assert_eq!(user, Self::user(requested));
        self.log(&format!("open:{user}"));
        Ok(self
            .profiles
            .borrow()
            .contains(requested)
            .then(|| user.to_owned()))
    }

    fn open_session_only_local_state(
        &self,
        temporary: &Self::Temporary,
        server: &str,
        user: &str,
    ) -> Result<Option<Self::Store>> {
        assert_eq!(server, SERVER);
        assert_eq!(user, temporary);
        self.log(&format!("open-temporary:{user}"));
        Ok(Some(user.to_owned()))
    }

    fn forget(&self, requested: &SessionHandle) -> Result<SessionRemoval> {
        self.log(&format!("forget:{}", Self::user(requested)));
        self.profiles
            .borrow_mut()
            .retain(|profile| profile != requested);
        if self.active.borrow().as_ref() == Some(requested) {
            *self.active.borrow_mut() = None;
            self.revision.set(self.revision.get() + 1);
            self.cleared.replace(None);
        }
        Ok(SessionRemoval::Removed)
    }

    fn sign_out(
        &self,
        requested: &SessionHandle,
        server: &str,
        user: &str,
    ) -> Result<SessionRemoval> {
        assert_eq!((server, user), (SERVER, Self::user(requested)));
        self.log(&format!("erase:{user}"));
        Ok(if self.profiles.borrow().contains(requested) {
            SessionRemoval::CleanupPending
        } else {
            SessionRemoval::Stale
        })
    }

    fn sign_out_session_only(
        &self,
        temporary: &Self::Temporary,
        server: &str,
        user: &str,
    ) -> Result<SessionRemoval> {
        assert_eq!(server, SERVER);
        assert_eq!(user, temporary);
        self.log(&format!("erase-temporary:{user}"));
        Ok(SessionRemoval::CleanupPending)
    }
}

#[test]
fn restores_only_active_and_binds_verified_scope_after_network() -> Result<()> {
    let sessions = Sessions(Fake::default());
    sessions.0.set_profiles(Some(handle(1)));
    let attempt = sessions.prepare_resume()?.unwrap();
    assert_eq!(
        &*sessions.0.events.borrow(),
        &["migrate", "index", "load:a", "index"]
    );
    assert_eq!(
        (
            &*attempt.saved().server,
            &*attempt.saved().user_id,
            &*attempt.saved().token
        ),
        (SERVER, "a", "fixture-a")
    );
    assert!(attempt.saved().login_session);
    let binding = sessions.finish_resume(attempt, SERVER, "a")?.unwrap();
    assert_eq!(sessions.open_local_state(&binding)?.as_deref(), Some("a"));
    assert_eq!(sessions.open_local_state(&binding)?.as_deref(), Some("a"));

    let attempt = sessions.prepare_resume()?.unwrap();
    assert!(matches!(
        sessions.finish_resume(attempt, SERVER, "b"),
        Err(Error::InvalidSessionRecord)
    ));
    let attempt = sessions.prepare_resume()?.unwrap();
    *sessions.0.active.borrow_mut() = Some(handle(2));
    assert!(sessions.finish_resume(attempt, SERVER, "a")?.is_none());
    assert!(
        !sessions
            .0
            .events
            .borrow()
            .iter()
            .any(|event| event == "load:b" || event == "open:b")
    );
    Ok(())
}

#[test]
fn missing_or_replaced_active_resume_never_falls_through_to_neighbor() -> Result<()> {
    let sessions = Sessions(Fake::default());
    sessions.0.set_profiles(None);
    assert!(sessions.prepare_resume()?.is_none());
    assert_eq!(&*sessions.0.events.borrow(), &["migrate", "index"]);
    sessions.0.set_profiles(Some(handle(1)));
    sessions.0.load_returns_missing.set(true);
    assert!(sessions.prepare_resume()?.is_none());
    sessions.0.load_returns_missing.set(false);
    sessions.0.switch_while_loading.set(true);
    assert!(sessions.prepare_resume()?.is_none());
    assert!(
        !sessions
            .0
            .events
            .borrow()
            .iter()
            .any(|event| event == "load:b")
    );
    Ok(())
}

#[test]
fn unavailable_store_is_the_only_automatic_session_only_fallback() -> Result<()> {
    let sessions = Sessions(Fake::default());
    sessions.0.set_profiles(Some(handle(2)));
    *sessions.0.migration_error.borrow_mut() = Some(Error::CredentialStoreUnavailable);
    let Remember::SessionOnly(binding) = sessions.remember_verified(&saved("a"), None)? else {
        panic!("expected local-only scope");
    };
    assert_eq!(sessions.0.active.borrow().as_ref(), Some(&handle(2)));
    assert_eq!(sessions.activate(&binding)?, Activation::SessionOnly);
    assert_eq!(sessions.open_local_state(&binding)?.as_deref(), Some("a"));
    assert_eq!(sessions.expire(&binding)?, None);
    assert_eq!(sessions.sign_out(&binding)?, SessionRemoval::CleanupPending);
    assert!(sessions.0.active.borrow().is_none());
    assert_eq!(
        &*sessions.0.events.borrow(),
        &[
            "index",
            "migrate",
            "temporary:a:-",
            "clear:a",
            "open-temporary:a",
            "erase-temporary:a"
        ]
    );
    for error in [
        Error::CredentialStoreAccessFailed,
        Error::InvalidSessionRecord,
    ] {
        *sessions.0.remember_error.borrow_mut() = Some(error);
        assert!(sessions.remember_verified(&saved("a"), None).is_err());
    }
    assert_eq!(
        sessions
            .0
            .events
            .borrow()
            .iter()
            .filter(|event| event.starts_with("temporary:"))
            .count(),
        1
    );
    Ok(())
}

#[test]
fn saved_replacement_for_temporary_use_requires_explicit_handle() -> Result<()> {
    let sessions = Sessions(Fake::default());
    let a1 = handle(1);
    sessions.0.set_profiles(Some(a1.clone()));
    sessions.0.write_denied.set(true);
    *sessions.0.temporary_error.borrow_mut() = Some(Error::SessionScopeConflict {
        remembered: Some(a1.clone()),
    });
    assert!(matches!(
        sessions.remember_verified(&saved("a"), None),
        Err(Error::SessionScopeConflict { remembered: Some(current) }) if current == a1
    ));
    sessions.0.write_denied.set(false);
    let Remember::SessionOnly(binding) = sessions.remember_verified(&saved("a"), Some(&a1))? else {
        panic!("confirmation stays local-only when the store recovers");
    };
    assert_eq!(sessions.activate(&binding)?, Activation::SessionOnly);
    assert_eq!(
        &*sessions.0.events.borrow(),
        &[
            "index",
            "migrate",
            "remember:a",
            "temporary:a:-",
            "index",
            "temporary:a:a",
            "clear:a"
        ]
    );
    Ok(())
}

#[test]
fn stale_replacement_confirmation_never_attempts_a_persisted_login() -> Result<()> {
    let sessions = Sessions(Fake::default());
    let a1 = handle(1);
    let a2: SessionHandle = serde_json::from_value(serde_json::json!({
        "account": a1.account_key(),
        "generation": format!("{:064x}", 4),
    }))
    .unwrap();
    *sessions.0.profiles.borrow_mut() = vec![a2.clone(), handle(2)];
    *sessions.0.active.borrow_mut() = Some(a2.clone());
    assert!(matches!(
        sessions.remember_verified(&saved("a"), Some(&a1)),
        Err(Error::SessionScopeConflict { remembered: Some(current) }) if current == a2
    ));
    assert_eq!(sessions.0.active.borrow().as_ref(), Some(&a2));
    assert_eq!(&*sessions.0.events.borrow(), &["index", "temporary:a:a"]);
    Ok(())
}

#[test]
fn proven_os_write_denial_opens_the_exact_temporary_writer() -> Result<()> {
    let sessions = Sessions(Fake::default());
    sessions.0.set_profiles(Some(handle(2)));
    sessions.0.write_denied.set(true);
    let Remember::SessionOnly(binding) = sessions.remember_verified(&saved("a"), None)? else {
        panic!("expected local-only scope after OS write denial");
    };
    assert_eq!(sessions.open_local_state(&binding)?.as_deref(), Some("a"));
    assert_eq!(sessions.0.active.borrow().as_ref(), Some(&handle(2)));
    assert_eq!(
        &*sessions.0.events.borrow(),
        &[
            "index",
            "migrate",
            "remember:a",
            "temporary:a:-",
            "open-temporary:a"
        ]
    );
    Ok(())
}

#[test]
fn uncertain_publication_retains_exact_handle_and_requires_explicit_selection() -> Result<()> {
    let sessions = Sessions(Fake::default());
    sessions.0.set_profiles(Some(handle(2)));
    *sessions.0.remember_error.borrow_mut() =
        Some(Error::SessionCommitUncertain { handle: handle(1) });
    let Remember::Uncertain(binding) = sessions.remember_verified(&saved("a"), None)? else {
        panic!("expected uncertain publication");
    };
    assert_eq!(sessions.0.active.borrow().as_ref(), Some(&handle(2)));
    assert!(sessions.resolve(&binding)?);
    assert_eq!(sessions.activate(&binding)?, Activation::Selected);
    assert_eq!(sessions.0.active.borrow().as_ref(), Some(&handle(1)));
    assert_eq!(sessions.sign_out(&binding)?, SessionRemoval::CleanupPending);
    assert_eq!(sessions.expire(&binding)?, Some(SessionRemoval::Removed));
    assert!(!sessions.resolve(&binding)?);
    assert_eq!(sessions.activate(&binding)?, Activation::Stale);
    assert_eq!(sessions.sign_out(&binding)?, SessionRemoval::Stale);
    assert_eq!(
        &*sessions.0.events.borrow(),
        &[
            "index",
            "migrate",
            "remember:a",
            "index",
            "select:a",
            "erase:a",
            "forget:a",
            "index",
            "select:a",
            "erase:a"
        ]
    );
    Ok(())
}

#[test]
fn resume_401_forgets_original_handle_and_preserves_new_selection() -> Result<()> {
    let sessions = Sessions(Fake::default());
    sessions.0.set_profiles(Some(handle(1)));
    let a = sessions.prepare_resume()?.unwrap();
    *sessions.0.active.borrow_mut() = Some(handle(2));
    assert_eq!(
        sessions.expire_saved(&a.into_handle())?,
        SessionRemoval::Removed
    );
    assert_eq!(sessions.0.active.borrow().as_ref(), Some(&handle(2)));
    assert_eq!(&*sessions.0.profiles.borrow(), &[handle(2)]);
    assert_eq!(
        &*sessions.0.events.borrow(),
        &["migrate", "index", "load:a", "index", "forget:a"]
    );
    Ok(())
}

#[test]
fn verified_credential_is_selected_only_after_the_worker_accepts_it() -> Result<()> {
    let sessions = Sessions(Fake::default());
    sessions.0.set_profiles(Some(handle(2)));
    let Remember::Remembered(binding) = sessions.remember_verified(&saved("a"), None)? else {
        panic!("expected saved scope");
    };
    assert_eq!(sessions.0.active.borrow().as_ref(), Some(&handle(2)));
    assert_eq!(sessions.activate(&binding)?, Activation::Selected);
    assert_eq!(sessions.open_local_state(&binding)?.as_deref(), Some("a"));
    assert_eq!(
        &*sessions.0.events.borrow(),
        &["index", "migrate", "remember:a", "select:a", "open:a"]
    );
    Ok(())
}

#[test]
fn temporary_activation_retries_own_clear_and_keeps_a_new_choice() -> Result<()> {
    let sessions = Sessions(Fake::default());
    let b = handle(2);
    let c = handle(3);
    sessions.0.set_profiles(Some(b.clone()));
    sessions.0.profiles.borrow_mut().push(c.clone());

    let prepare = || -> Result<Binding<String>> {
        *sessions.0.remember_error.borrow_mut() = Some(Error::CredentialStoreUnavailable);
        let Remember::SessionOnly(binding) = sessions.remember_verified(&saved("a"), None)? else {
            panic!("expected temporary binding");
        };
        Ok(binding)
    };

    let waiting = prepare()?;
    assert_eq!(sessions.0.active.borrow().as_ref(), Some(&b));
    sessions.0.set_active(&c)?;
    assert_eq!(sessions.activate(&waiting)?, Activation::Stale);
    assert_eq!(sessions.0.active.borrow().as_ref(), Some(&c));
    sessions.0.set_active(&b)?;
    assert_eq!(sessions.activate(&waiting)?, Activation::Stale);
    assert_eq!(sessions.0.active.borrow().as_ref(), Some(&b));

    let accepted = prepare()?;
    sessions.0.fail_clear_sync.set(true);
    assert!(matches!(
        sessions.activate(&accepted),
        Err(Error::DraftIo(_))
    ));
    assert!(sessions.prepare_resume()?.is_none());
    assert_eq!(sessions.activate(&accepted)?, Activation::SessionOnly);
    sessions.0.set_active(&b)?;
    assert_eq!(sessions.activate(&accepted)?, Activation::Stale);
    assert_eq!(sessions.expire(&accepted)?, None);
    assert_eq!(sessions.0.active.borrow().as_ref(), Some(&b));
    Ok(())
}

impl switch::SwitchCatalog for Fake {
    fn set_active_if(
        &self,
        target: &SessionHandle,
        expected: Option<&SessionHandle>,
        revision: u64,
    ) -> Result<bool> {
        if self.active.borrow().as_ref() != expected || self.revision.get() != revision {
            return Ok(false);
        }
        self.set_active(target)
    }
}

#[test]
fn explicit_switch_rejects_a_held_reply_after_a_b_a() -> Result<()> {
    let sessions = Sessions(Fake::default());
    let a = handle(1);
    let b = handle(2);
    sessions.0.set_profiles(Some(a.clone()));

    let held = sessions.prepare_switch(&b, Some(&a), 0)?.unwrap();
    let (_, held) = sessions.verify_switch(held, SERVER, "b")?.unwrap();
    let prepared = sessions.prepare_switch(&b, Some(&a), 0)?.unwrap();
    assert_eq!(prepared.saved().user_id, "b");
    assert_eq!(sessions.0.active.borrow().as_ref(), Some(&a));
    let (binding, proof) = sessions.verify_switch(prepared, SERVER, "b")?.unwrap();
    assert!(binding.matches_identity(SERVER, "b"));
    assert_eq!(sessions.0.active.borrow().as_ref(), Some(&a));
    assert_eq!(sessions.commit_switch(proof)?, Some(()));
    assert_eq!(sessions.0.active.borrow().as_ref(), Some(&b));

    let back = sessions.prepare_switch(&a, Some(&b), 1)?.unwrap();
    let (_, back) = sessions.verify_switch(back, SERVER, "a")?.unwrap();
    assert_eq!(sessions.commit_switch(back)?, Some(()));
    assert_eq!(sessions.commit_switch(held)?, None);
    assert!(sessions.prepare_switch(&b, Some(&a), 0)?.is_none());
    assert_eq!(sessions.0.active.borrow().as_ref(), Some(&a));
    assert_eq!(sessions.0.revision.get(), 2);
    Ok(())
}

#[test]
fn explicit_switch_only_accepts_verified_identity_and_current_target_generation() -> Result<()> {
    let sessions = Sessions(Fake::default());
    let a = handle(1);
    let b = handle(2);
    sessions.0.set_profiles(Some(a.clone()));
    for (server, user) in [
        (SERVER, "a"),
        ("https://other.invalid/chat", "b"),
        ("https://fixture.example:8443/chat", "b"),
        ("https://fixture.example/other-chat", "b"),
    ] {
        let prepared = sessions.prepare_switch(&b, Some(&a), 0)?.unwrap();
        assert!(matches!(
            sessions.verify_switch(prepared, server, user),
            Err(Error::InvalidSessionRecord)
        ));
    }
    let still_unverified = sessions.prepare_switch(&b, Some(&a), 0)?.unwrap();
    let prepared = sessions.prepare_switch(&b, Some(&a), 0)?.unwrap();
    let (binding, proof) = sessions.verify_switch(prepared, SERVER, "b")?.unwrap();
    let replacement: SessionHandle = serde_json::from_value(serde_json::json!({
        "account": b.account_key(),
        "generation": format!("{:064x}", 3)
    }))
    .unwrap();
    sessions.0.profiles.borrow_mut()[1] = replacement.clone();
    assert!(
        sessions
            .verify_switch(still_unverified, SERVER, "b")?
            .is_none()
    );
    assert!(sessions.open_local_state(&binding)?.is_none());
    assert_eq!(sessions.commit_switch(proof)?, None);

    let verified = sessions.prepare_switch(&replacement, Some(&a), 0)?.unwrap();
    assert_eq!(verified.into_handle(), replacement);
    assert_eq!(sessions.0.active.borrow().as_ref(), Some(&a));
    assert_eq!(sessions.0.revision.get(), 0);
    Ok(())
}

#[test]
fn first_switch_can_install_a_background_worker_before_committing_active() -> Result<()> {
    use crate::account_runtime::{AccountKey, AccountRuntime};

    let sessions = Sessions(Fake::default());
    let a = handle(1);
    let b = handle(2);
    sessions.0.set_profiles(Some(a.clone()));
    let mut registry = AccountRuntime::default();
    let a_id = registry
        .reserve(AccountKey::new(SERVER, "a"), a.clone())
        .unwrap();
    registry.install(&a_id, "a").unwrap();
    let active = registry.prepare_activation(&a_id).unwrap();
    assert_eq!(
        registry.commit_activation(&active, || Ok::<_, Error>(Some(())))?,
        Some(())
    );

    let prepared = sessions.prepare_switch(&b, Some(&a), 0)?.unwrap();
    let (binding, proof) = sessions.verify_switch(prepared, SERVER, "b")?.unwrap();
    let key = AccountKey::new(SERVER, "b");
    let b_id = registry
        .reserve(key.clone(), proof.handle().clone())
        .unwrap();
    assert_eq!(registry.reserve(key.clone(), b.clone()), Err(b_id.clone()));
    let pending = registry.prepare_activation(&b_id).unwrap();
    assert_eq!(
        registry.commit_activation(&pending, || -> Result<Option<()>> {
            panic!("catalog write before startup")
        })?,
        None
    );

    // The target's exact store opens while A is still the persisted and visible account.
    let storage = sessions.open_local_state(&binding)?.unwrap();
    assert_eq!(storage, "b");
    registry.install(&b_id, "b").unwrap();
    assert_eq!(sessions.0.active.borrow().as_ref(), Some(&a));
    assert_eq!(registry.foreground(&active), Some(&"a"));
    assert_eq!(registry.foreground(&pending), None);
    assert!(registry.cancel_activation(&pending));
    assert_eq!(
        registry.commit_activation(&pending, || sessions.commit_switch(proof))?,
        None
    );
    assert_eq!(sessions.0.revision.get(), 0);

    let prepared = sessions.prepare_switch(&b, Some(&a), 0)?.unwrap();
    let (_, proof) = sessions.verify_switch(prepared, SERVER, "b")?.unwrap();
    assert_eq!(registry.ready_for(&key, proof.handle()), Some(&b_id));
    let next = registry.prepare_activation(&b_id).unwrap();
    assert_eq!(
        registry.commit_activation(&next, || sessions.commit_switch(proof))?,
        Some(())
    );
    assert_eq!(registry.foreground(&next), Some(&"b"));
    assert_eq!(sessions.0.active.borrow().as_ref(), Some(&b));
    assert_eq!(sessions.0.revision.get(), 1);
    assert_eq!(
        sessions
            .0
            .events
            .borrow()
            .iter()
            .filter(|event| *event == "open:b")
            .count(),
        1
    );
    Ok(())
}

#[test]
fn explicit_switch_propagates_a_credential_read_error_without_opening_a_writer() -> Result<()> {
    let sessions = Sessions(Fake::default());
    let a = handle(1);
    let b = handle(2);
    sessions.0.set_profiles(Some(a.clone()));
    *sessions.0.load_error.borrow_mut() = Some(Error::CredentialStoreAccessFailed);
    assert!(matches!(
        sessions.prepare_switch(&b, Some(&a), 0),
        Err(Error::CredentialStoreAccessFailed)
    ));
    assert_eq!(&*sessions.0.events.borrow(), &["index", "load:b"]);
    assert_eq!(sessions.0.active.borrow().as_ref(), Some(&a));
    assert_eq!(sessions.0.revision.get(), 0);
    Ok(())
}
