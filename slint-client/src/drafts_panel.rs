use crate::{
    Command, DraftRow, Drafts, Postroom, Sender, Ui,
    controller::drafts_panel::{Action, Panel, PanelGuard},
};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::{
    cell::RefCell,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub(crate) fn wire(ui: &Postroom, state: &Ui, commands: &Sender) {
    let callbacks = ui.global::<Drafts>();
    let send = {
        let (state, commands) = (state.clone(), commands.clone());
        move |action| {
            let state = state.lock().unwrap();
            let _ = commands.send(Command::DraftPanel(
                state.view.epoch,
                state.view.intent,
                action,
            ));
        }
    };
    let visible = Rc::new(RefCell::new(None::<PanelGuard>));
    let discarding = Rc::new(RefCell::new(None::<(String, PanelGuard)>));
    callbacks.on_show({
        let (send, visible) = (send.clone(), visible.clone());
        move || {
            // A duplicate activation from the popup must not replace the active session.
            let mut active = visible.borrow_mut();
            if active
                .as_ref()
                .is_some_and(|guard| guard.load(Ordering::Acquire))
            {
                return;
            }
            let guard = Arc::new(AtomicBool::new(true));
            *active = Some(guard.clone());
            send(Action::Show(guard));
        }
    });
    callbacks.on_close({
        let send = send.clone();
        move || {
            if let Some(guard) = visible.borrow_mut().take() {
                guard.store(false, Ordering::Release);
                send(Action::Close(guard));
            }
        }
    });
    callbacks.on_refresh({
        let send = send.clone();
        move || send(Action::Refresh)
    });
    callbacks.on_load_more({
        let send = send.clone();
        move || send(Action::More)
    });
    callbacks.on_open({
        let send = send.clone();
        move |id| send(Action::Open(id.into()))
    });
    callbacks.on_cancel({
        let (send, discarding) = (send.clone(), discarding.clone());
        move |id| {
            if let Some((active, guard)) = discarding.borrow().as_ref()
                && active == id.as_str()
            {
                guard.store(false, Ordering::Release);
            }
            send(Action::Cancel(id.into()));
        }
    });
    callbacks.on_confirm({
        let send = send.clone();
        move |id| {
            let mut active = discarding.borrow_mut();
            if active
                .as_ref()
                .is_some_and(|(key, guard)| key == id.as_str() && guard.load(Ordering::Acquire))
            {
                return;
            }
            let guard = Arc::new(AtomicBool::new(true));
            *active = Some((id.as_str().into(), guard.clone()));
            send(Action::Confirm(id.into(), guard));
        }
    });
    callbacks.on_prepare({
        let state = state.clone();
        move |id| {
            let (epoch, edit) = {
                let ui = state.lock().unwrap();
                (ui.view.epoch, ui.edit)
            };
            let state = state.clone();
            send(Action::Prepare(
                id.into(),
                Box::new(move || {
                    let ui = state.lock().unwrap();
                    ui.view.epoch == epoch && ui.edit == edit
                }),
            ));
        }
    });
}

pub(crate) fn render(ui: &Postroom, panel: &Panel, old: &Panel) {
    if panel == old {
        return;
    }
    let ui = ui.global::<Drafts>();
    if panel.rows != old.rows {
        let rows = panel
            .rows
            .iter()
            .map(|row| DraftRow {
                id: row.id.as_str().into(),
                title: row.title.as_str().into(),
                detail: row.detail.as_str().into(),
                pending: row.pending,
            })
            .collect::<Vec<_>>();
        ui.set_rows(ModelRc::new(VecModel::from(rows)));
    }
    ui.set_busy(panel.busy);
    ui.set_more(panel.more);
    ui.set_message(panel.message.as_str().into());
    ui.set_confirmation(panel.confirmation.as_str().into());
    ui.set_confirmation_label(panel.confirmation_label.as_str().into());
    ui.set_visible(panel.visible);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::drafts_panel::Row;
    use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
    use slint::platform::PointerEventButton;
    use std::time::Duration;

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered workspace controls"]
    fn workspace_opens_drafts_and_cancel_does_not_confirm() {
        assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.window().set_size(slint::PhysicalSize::new(700, 600));
        ui.set_signed_in(true);
        ui.set_account_label("Fixture account".into());
        ui.set_selected_room("fixture-room".into());
        ui.show().unwrap();
        let (send, mut commands) = tokio::sync::mpsc::unbounded_channel();
        wire(&ui, &Ui::default(), &send);

        let click = |label| {
            ElementHandle::find_by_accessible_label(&ui, label)
                .find(|item| item.accessible_role() == Some(AccessibleRole::Button))
                .unwrap_or_else(|| panic!("Missing button {label}"))
                .mock_single_click(PointerEventButton::Left);
            mock_elapsed_time(Duration::from_millis(32));
        };
        mock_elapsed_time(Duration::from_millis(32));
        click("Workspace menu");
        click("Drafts");
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::DraftPanel(_, _, Action::Show(_)))
        ));
        let panel = Panel {
            visible: true,
            rows: vec![Row {
                id: "opaque-row".into(),
                title: "Fixture channel".into(),
                detail: "Channel draft".into(),
                pending: false,
            }],
            ..Panel::default()
        };
        render(&ui, &panel, &Panel::default());
        mock_elapsed_time(Duration::from_millis(32));
        click("Discard draft: Fixture channel · Channel draft");
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::DraftPanel(_, _, Action::Prepare(id, _))) if id == "opaque-row"
        ));
        render(
            &ui,
            &Panel {
                confirmation: "fixture-confirm".into(),
                ..panel.clone()
            },
            &panel,
        );
        mock_elapsed_time(Duration::from_millis(32));
        click("Cancel");
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::DraftPanel(_, _, Action::Cancel(id))) if id == "fixture-confirm"
        ));
        assert!(commands.try_recv().is_err());
    }
}
