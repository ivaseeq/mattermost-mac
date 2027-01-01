use crate::{
    AccountRow, Accounts, Postroom,
    account_dispatch::{ExitScope, verify_remembered},
};
#[cfg(not(test))]
use local_state::SessionCatalog;
use local_state::{SavedSession, SessionHandle, SessionIndex};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::{cell::RefCell, rc::Rc};

pub(crate) struct Account<H> {
    pub handle: H,
    pub row: AccountRow,
}

/// Read off the UI thread. Credentials stay in the catalog read and never enter a frame.
pub(crate) fn remembered_rows() -> local_state::Result<(SessionIndex, Vec<Account<SessionHandle>>)>
{
    catalog_rows(false)
}

pub(crate) fn startup_rows() -> local_state::Result<(SessionIndex, Vec<Account<SessionHandle>>)> {
    catalog_rows(true)
}

#[cfg(not(test))]
fn catalog_rows(
    require_success: bool,
) -> local_state::Result<(SessionIndex, Vec<Account<SessionHandle>>)> {
    let catalog = SessionCatalog::open()?;
    read_remembered_rows(
        || catalog.index(),
        |handle| catalog.load(handle),
        require_success,
    )
}

#[cfg(test)]
fn catalog_rows(
    require_success: bool,
) -> local_state::Result<(SessionIndex, Vec<Account<SessionHandle>>)> {
    Account::remembered_fixture_rows(require_success)
}

pub(crate) fn read_remembered_rows(
    read_index: impl Fn() -> local_state::Result<SessionIndex>,
    load: impl Fn(&SessionHandle) -> local_state::Result<Option<SavedSession>>,
    require_success: bool,
) -> local_state::Result<(SessionIndex, Vec<Account<SessionHandle>>)> {
    let index = read_index()?;
    let mut rows = Vec::new();
    for handle in &index.profiles {
        let saved = match load(handle) {
            Ok(Some(saved)) => saved,
            Err(error) if require_success => return Err(error),
            _ => continue,
        };
        rows.push(Account {
            handle: handle.clone(),
            row: AccountRow {
                label: saved.user_id.as_str().into(),
                server: saved.server.as_str().into(),
                state: "online".into(),
                remembered: true,
                ..Default::default()
            },
        });
    }
    let current = read_index()?;
    if current.active_revision != index.active_revision || current.profiles != index.profiles {
        rows.clear();
        return Ok((current, rows));
    }
    Ok((index, rows))
}

/// Probe the exact pair before enabling account switching. The
/// verification proofs are dropped here. Selection still verifies at click time.
pub(crate) async fn verify_handoff_pair(
    index: &SessionIndex,
    rows: &mut [Account<SessionHandle>],
    source: &SessionHandle,
) -> bool {
    let [first, second] = index.profiles.as_slice() else {
        return false;
    };
    let [left, right] = rows else { return false };
    if first.account_key() == second.account_key()
        || index.active.as_ref() != Some(source)
        || ![&left.handle, &right.handle].contains(&first)
        || ![&left.handle, &right.handle].contains(&second)
        || !crate::login_form::handoff_pair(left.row.server.as_str(), right.row.server.as_str())
    {
        return false;
    }
    let verify = |handle: SessionHandle| {
        verify_remembered(handle, Some(source.clone()), index.active_revision)
    };
    let (a, b) = tokio::join!(verify(left.handle.clone()), verify(right.handle.clone()));
    let temporarily_unavailable = mm_client::Error::Http(503u16.try_into().unwrap()).to_string();
    let mut switch_available = true;
    for (row, result) in [(left, a), (right, b)] {
        match result {
            Ok(Some(verified)) if verified.target == row.handle => {
                row.row.label = verified.account.username().into();
                row.row.login = row.row.label.clone();
            }
            // The exact current worker and selected generation are still the
            // source of the switch. A 503 on that source cannot authorize a
            // target, but it need not block an independently verified target.
            Err(error) if &row.handle == source && error == temporarily_unavailable => {
                row.row.state = "unavailable".into();
            }
            _ => {
                row.row.state = "unavailable".into();
                switch_available = false;
            }
        }
    }
    switch_available
}

/// One coherent publication from the registry and the workspace owner.
pub(crate) struct Frame<H, F> {
    // Stamped by the publisher before scheduling UI delivery.
    pub publication: u64,
    pub scope: ExitScope,
    pub revision: u64,
    pub selected: Option<H>,
    pub foreground: Option<F>,
    // The workspace actually running in the window, if it has a remembered handle.
    pub active: Option<H>,
    pub busy: bool,
    pub accounts: Vec<Account<H>>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SwitchRequest<H, F> {
    pub target: H,
    pub expected: Option<H>,
    pub foreground: Option<F>,
    pub revision: u64,
}

pub(crate) struct Projection<H, F> {
    frame: Option<Frame<H, F>>,
    next_key: u64,
}

impl<H, F> Default for Projection<H, F> {
    fn default() -> Self {
        Self {
            frame: None,
            next_key: 0,
        }
    }
}

impl<H: Clone + Eq, F: Clone + Eq> Projection<H, F> {
    fn replace(&mut self, mut frame: Frame<H, F>) -> bool {
        let previous = self.frame.as_ref();
        if previous.is_some_and(|last| {
            frame.publication <= last.publication
                || frame.revision < last.revision
                || (frame.revision == last.revision && frame.selected != last.selected)
        }) {
            return false;
        }
        let same_revision = previous.filter(|last| {
            last.scope == frame.scope
                && last.revision == frame.revision
                && last.foreground == frame.foreground
        });
        for account in &mut frame.accounts {
            account.row.active = frame.active.as_ref() == Some(&account.handle);
            account.row.key = if let Some(old) = same_revision.and_then(|last| {
                last.accounts
                    .iter()
                    .find(|old| old.handle == account.handle)
            }) {
                old.row.key.clone()
            } else {
                self.next_key = self
                    .next_key
                    .checked_add(1)
                    .expect("account row key exhausted");
                self.next_key.to_string().into()
            };
        }
        self.frame = Some(frame);
        true
    }

    fn resolve(&self, key: &str) -> Option<SwitchRequest<H, F>> {
        let frame = self.frame.as_ref().filter(|frame| !frame.busy)?;
        let account = frame
            .accounts
            .iter()
            .find(|account| account.row.key.as_str() == key)?;
        if account.row.active || !account.row.remembered || account.row.state != "online" {
            return None;
        }
        Some(SwitchRequest {
            target: account.handle.clone(),
            expected: frame.selected.clone(),
            foreground: frame.foreground.clone(),
            revision: frame.revision,
        })
    }

    /// Publish only registry-backed rows after checking the registry foreground.
    /// A switch does not change the active row until the workspace owner publishes it.
    pub(crate) fn publish(&mut self, ui: &Postroom, frame: Frame<H, F>) -> bool {
        if !self.replace(frame) {
            return false;
        }
        let frame = self.frame.as_ref().unwrap();
        let accounts = ui.global::<Accounts>();
        let rows: Vec<_> = frame
            .accounts
            .iter()
            .map(|account| account.row.clone())
            .collect();
        let tabs: Vec<_> = rows
            .iter()
            .filter(|row| row.active)
            .chain(rows.iter().filter(|row| !row.active))
            .take(2)
            .cloned()
            .collect();
        accounts.set_rows(ModelRc::new(VecModel::from(rows)));
        accounts.set_tabs(ModelRc::new(VecModel::from(tabs)));
        accounts.set_row_publication(frame.publication.to_string().into());
        accounts.set_busy(frame.busy);
        true
    }

    pub(crate) fn set_busy(&mut self, ui: &Postroom, busy: bool) {
        if let Some(frame) = &mut self.frame {
            frame.busy = busy;
        }
        let accounts = ui.global::<Accounts>();
        if busy {
            // Retain the previous labels while verification is pending, but
            // retire any manager selection tied to that publication.
            accounts.set_row_publication("".into());
        }
        accounts.set_busy(busy);
    }
}

/// Dispatch on the UI thread. The receiver must validate the exact selection
/// and foreground activation, then capture pending edits under that workspace
/// before starting a switch.
pub(crate) fn wire<H: Clone + Eq + 'static, F: Clone + Eq + 'static>(
    ui: &Postroom,
    projection: Rc<RefCell<Projection<H, F>>>,
    dispatch: impl Fn(ExitScope, SwitchRequest<H, F>) + 'static,
) {
    ui.global::<Accounts>().on_switch_account(move |key| {
        let resolved = {
            let projection = projection.borrow();
            projection
                .resolve(key.as_str())
                .zip(projection.frame.as_ref().map(|frame| frame.scope))
        };
        if let Some((request, scope)) = resolved {
            dispatch(scope, request);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::Model;

    fn frame(publication: u64, revision: u64, handles: &[u8]) -> Frame<u8, u64> {
        Frame {
            publication,
            scope: ExitScope::for_test(1),
            revision,
            selected: Some(1),
            foreground: Some(17),
            active: Some(1),
            busy: false,
            accounts: handles
                .iter()
                .map(|&handle| Account {
                    handle,
                    row: AccountRow {
                        label: "Same name".into(),
                        server: "https://example.test".into(),
                        login: "sam".into(),
                        state: "online".into(),
                        remembered: true,
                        ..Default::default()
                    },
                })
                .collect(),
        }
    }

    #[test]
    fn equal_labels_and_reordered_rows_resolve_the_exact_handle() {
        let mut projection = Projection::default();
        assert!(projection.replace(frame(1, 8, &[1, 2, 3])));
        let key = projection.frame.as_ref().unwrap().accounts[1]
            .row
            .key
            .clone();
        let active = projection.frame.as_ref().unwrap().accounts[0]
            .row
            .key
            .clone();
        assert!(projection.replace(frame(2, 8, &[3, 1, 2])));
        assert_eq!(
            projection.resolve(key.as_str()),
            Some(SwitchRequest {
                target: 2,
                expected: Some(1),
                foreground: Some(17),
                revision: 8
            })
        );
        assert!(projection.resolve(active.as_str()).is_none());
    }

    #[test]
    fn old_revision_and_replaced_generation_cannot_select_the_new_row() {
        let mut projection = Projection::default();
        assert!(projection.replace(frame(1, 8, &[1, 2])));
        let old = projection.frame.as_ref().unwrap().accounts[1]
            .row
            .key
            .clone();
        assert!(projection.replace(frame(2, 8, &[1, 3])));
        assert!(projection.resolve(old.as_str()).is_none());
        let current = projection.frame.as_ref().unwrap().accounts[1]
            .row
            .key
            .clone();
        assert!(projection.replace(frame(3, 9, &[1, 3])));
        assert!(projection.resolve(current.as_str()).is_none());
        assert!(!projection.replace(frame(4, 8, &[1, 2])));
        let fresh = projection.frame.as_ref().unwrap().accounts[1]
            .row
            .key
            .clone();
        assert_eq!(
            projection.resolve(fresh.as_str()),
            Some(SwitchRequest {
                target: 3,
                expected: Some(1),
                foreground: Some(17),
                revision: 9
            })
        );

        let mut busy = frame(4, 9, &[1, 3]);
        busy.busy = true;
        assert!(projection.replace(busy));
        assert!(projection.resolve(fresh.as_str()).is_none());
        let mut expired = frame(5, 9, &[1, 3]);
        expired.accounts[1].row.state = "expired".into();
        assert!(projection.replace(expired));
        assert!(projection.resolve(fresh.as_str()).is_none());
    }
    #[test]
    fn late_publication_cannot_restore_an_old_background_generation() {
        let mut projection = Projection::default();
        assert!(projection.replace(frame(10, 8, &[1, 2])));
        let old_key = projection.frame.as_ref().unwrap().accounts[1]
            .row
            .key
            .clone();
        assert!(projection.replace(frame(12, 8, &[1, 3])));
        let new_key = projection.frame.as_ref().unwrap().accounts[1]
            .row
            .key
            .clone();

        assert!(!projection.replace(frame(11, 8, &[1, 2])));
        assert!(!projection.replace(frame(12, 8, &[1, 2])));
        assert!(projection.resolve(old_key.as_str()).is_none());
        assert_eq!(
            projection.resolve(new_key.as_str()),
            Some(SwitchRequest {
                target: 3,
                expected: Some(1),
                foreground: Some(17),
                revision: 8,
            })
        );
    }

    #[test]
    fn reactivating_the_same_worker_retires_the_old_row_keys() {
        let mut projection = Projection::default();
        assert!(projection.replace(frame(1, 8, &[1, 2])));
        let old = projection.frame.as_ref().unwrap().accounts[1]
            .row
            .key
            .clone();
        let mut reactivated = frame(2, 8, &[1, 2]);
        reactivated.foreground = Some(18);
        assert!(projection.replace(reactivated));
        assert!(projection.resolve(old.as_str()).is_none());
        let fresh = projection.frame.as_ref().unwrap().accounts[1]
            .row
            .key
            .clone();
        assert_eq!(
            projection.resolve(fresh.as_str()),
            Some(SwitchRequest {
                target: 2,
                expected: Some(1),
                foreground: Some(18),
                revision: 8,
            })
        );
    }

    #[test]
    fn slint_switch_dispatches_without_optimistically_selecting_the_target() {
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        let projection = Rc::new(RefCell::new(Projection::default()));
        let requests = Rc::new(RefCell::new(Vec::new()));
        let observed = requests.clone();
        wire(&ui, projection.clone(), move |scope, request| {
            observed.borrow_mut().push((scope, request));
        });
        projection.borrow_mut().publish(&ui, frame(1, 8, &[1, 2]));
        let accounts = ui.global::<Accounts>();
        let key = accounts.get_rows().row_data(1).unwrap().key;
        accounts.invoke_switch_account(key.clone());
        assert!(requests.borrow()[0].0 == ExitScope::for_test(1));
        assert_eq!(requests.borrow()[0].1.target, 2);
        assert!(accounts.get_rows().row_data(0).unwrap().active);
        assert!(!accounts.get_rows().row_data(1).unwrap().active);

        projection.borrow_mut().publish(&ui, frame(2, 9, &[1, 2]));
        accounts.invoke_switch_account(key);
        assert_eq!(requests.borrow().len(), 1);

        let vacant = |publication| {
            let mut frame = frame(publication, 10, &[1, 2]);
            frame.active = None;
            frame.selected = None;
            frame.foreground = None;
            frame.scope = ExitScope::for_test(publication);
            frame
        };
        projection.borrow_mut().publish(&ui, vacant(3));
        let old_login_key = accounts.get_rows().row_data(1).unwrap().key;
        projection.borrow_mut().publish(&ui, vacant(4));
        accounts.invoke_switch_account(old_login_key);
        assert_eq!(requests.borrow().len(), 1);
        let key = accounts.get_rows().row_data(1).unwrap().key;
        accounts.invoke_switch_account(key);
        assert_eq!(requests.borrow().len(), 2);
        assert!(requests.borrow()[1].0 == ExitScope::for_test(4));
        assert_eq!(requests.borrow()[1].1.target, 2);
        assert!(requests.borrow()[1].1.foreground.is_none());
    }
}

#[test]
fn startup_handoff_distinguishes_unreadable_credentials_from_missing_rows() {
    let a: SessionHandle = serde_json::from_value(serde_json::json!({
        "account": "01".repeat(32),
        "generation": "02".repeat(32),
    }))
    .unwrap();
    let index = || {
        Ok(SessionIndex {
            active: Some(a.clone()),
            profiles: vec![a.clone()],
            active_revision: 1,
        })
    };
    let failed = |_: &SessionHandle| Err(local_state::Error::CredentialStoreAccessFailed);
    assert!(matches!(
        read_remembered_rows(index, |handle| failed(handle), true),
        Err(local_state::Error::CredentialStoreAccessFailed)
    ));
    assert!(
        read_remembered_rows(index, |_| Ok(None), true)
            .unwrap()
            .1
            .is_empty()
    );
    assert!(
        read_remembered_rows(index, |handle| failed(handle), false)
            .unwrap()
            .1
            .is_empty()
    );
}
