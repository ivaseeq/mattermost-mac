use crate::{
    Command, Navigation, Postroom, RetainedDrafts, Sender, Snapshot, Ui,
    controller::retained_drafts::{
        Action, Content, RestoreStatus, ReviewView, TextTicket, TextUse,
    },
};
use futures_util::future::{AbortHandle, Abortable};
use i_slint_core::{
    accessibility::AccessibleStringProperty, items::TextInput, window::WindowInner,
};
use slint::{ComponentHandle, SharedString};
use std::{cell::RefCell, ops::ControlFlow, rc::Rc, sync::atomic::Ordering};
use tokio::sync::oneshot;

fn scope(view: &Snapshot, intent: u64) -> SharedString {
    if !view.signed_in || intent != view.intent {
        return SharedString::default();
    }
    format!(
        "{}:{}:{}:{}",
        view.epoch, view.intent, view.selection.revision, view.membership_revision
    )
    .into()
}

fn review_was_dismissed(view: &Snapshot, panel: &RetainedDrafts<'_>) -> bool {
    !panel.get_dismissed_restore_scope().is_empty()
        && panel.get_dismissed_restore_scope() == scope(view, view.intent)
        && view.retained_drafts.review.as_ref().is_some_and(|review| {
            review.ticket.to_string() == panel.get_dismissed_restore_ticket().as_str()
        })
}

fn review<'a>(view: &'a Snapshot, panel: &RetainedDrafts<'_>) -> Option<&'a ReviewView> {
    let review = view.retained_drafts.review.as_ref()?;
    if review_was_dismissed(view, panel) {
        return None;
    }
    if panel.get_reviewing_unavailable() {
        return review.destination.is_none().then_some(review);
    }
    let destination = view.selection.destination(panel.get_reviewing_reply())?;
    (review.destination.as_ref() == Some(&destination)).then_some(review)
}

fn restore_editor_item(ui: &Postroom, reply: bool) -> Option<i_slint_core::item_tree::ItemRc> {
    let id = if reply {
        "reply-draft-editor"
    } else {
        "channel-draft-editor"
    };
    let root = WindowInner::from_pub(ui.window()).window_item_rc()?;
    let mut matched = None;
    let duplicate = root.visit_descendants(|item| {
        if item
            .accessible_string_property(AccessibleStringProperty::Id)
            .as_deref()
            == Some(id)
            && item.is_visible()
            && matched.replace(item.clone()).is_some()
        {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    });
    if duplicate.is_some() { None } else { matched }
}

fn empty_text_input(ui: &Postroom, reply: bool) -> bool {
    restore_editor_item(ui, reply)
        .and_then(|item| item.downcast::<TextInput>())
        .is_some_and(|editor| {
            let editor = editor.as_pin_ref();
            TextInput::FIELD_OFFSETS
                .text()
                .apply_pin(editor)
                .get()
                .is_empty()
                && TextInput::FIELD_OFFSETS
                    .preedit_text()
                    .apply_pin(editor)
                    .get()
                    .is_empty()
        })
}

fn restore_editor_revision(ui: &Postroom, state: &Ui, reply: bool) -> Option<u64> {
    if !empty_text_input(ui, reply) {
        return None;
    }
    let state = state.lock().unwrap();
    let view = &state.view;
    let key = view.selection.destination(reply)?;
    let (draft, files, uploading, delivery) = if reply {
        (
            &view.reply_draft,
            &view.reply_files,
            view.reply_uploading,
            &view.thread_delivery,
        )
    } else {
        (
            &view.draft,
            &view.draft_files,
            view.draft_uploading,
            &view.channel_delivery,
        )
    };
    (view.signed_in
        && !view.busy
        && !state.switching_account
        && !state.adding_account.load(Ordering::Acquire)
        && !state.pending.contains_key(&key)
        && draft.text.is_empty()
        && files.is_empty()
        && !uploading
        && !delivery.busy
        && delivery.attempt.is_empty()
        && ui.get_selected_team().as_str() == view.selection.team
        && ui.get_selected_room().as_str() == key.room
        && (!reply || key.root.as_deref() == Some(ui.get_thread_root().as_str())))
    .then_some(draft.edit)
}

type RestoreTask = Rc<RefCell<Option<AbortHandle>>>;

fn wire_restore(
    ui: &Postroom,
    state: &Ui,
    commands: &Sender,
    navigation: &Navigation,
) -> RestoreTask {
    let restore_task = RestoreTask::default();
    let task = restore_task.clone();
    let (window, state, commands, navigation) = (
        ui.as_weak(),
        state.clone(),
        commands.clone(),
        navigation.clone(),
    );
    ui.global::<RetainedDrafts>().on_restore(move || {
        let Some(ui) = window.upgrade() else {
            return false;
        };
        let panel = ui.global::<RetainedDrafts>();
        let reply = panel.get_reviewing_reply();
        let state_view = state.lock().unwrap();
        let view = &state_view.view;
        let intent = navigation.load(Ordering::Acquire);
        let expected = scope(view, intent);
        let Some(active_review) = review(view, &panel) else {
            return false;
        };
        let ticket: SharedString = active_review.ticket.to_string().into();
        if expected.is_empty()
            || panel.get_scope() != expected
            || panel.get_ticket() != ticket
            || !ui.get_retained_draft_open()
            || !panel.get_restore_mode()
            || panel.get_reviewing_unavailable()
            || panel.get_restore_pending()
            || panel.get_restore_status() == 3
            || panel.get_retiring()
            || !matches!(active_review.content, Content::Ready(_))
        {
            return false;
        }
        let (epoch, review_id) = (view.epoch, active_review.ticket);
        drop(state_view);
        let Some(revision) = restore_editor_revision(&ui, &state, reply) else {
            panel.set_restore_status(1);
            return false;
        };

        let (before_write, ready) = oneshot::channel::<oneshot::Sender<bool>>();
        let (result, complete) = oneshot::channel();
        if commands
            .send(Command::RetainedDraft(
                epoch,
                intent,
                Action::Restore {
                    review: review_id,
                    editor_revision: revision,
                    before_write,
                    reply: result,
                },
            ))
            .is_err()
        {
            panel.set_restore_status(2);
            return false;
        }
        panel.set_restore_status(0);
        panel.set_restore_pending(true);

        let (window, state, navigation) = (window.clone(), state.clone(), navigation.clone());
        let (abort, registration) = AbortHandle::new_pair();
        let next = slint::spawn_local(Abortable::new(
            async move {
                let current = |ui: &Postroom| {
                    let panel = ui.global::<RetainedDrafts>();
                    ui.get_retained_draft_open()
                        && panel.get_restore_mode()
                        && panel.get_restore_pending()
                        && !panel.get_retiring()
                        && panel.get_scope() == expected
                        && panel.get_ticket() == ticket
                        && panel.get_reviewing_reply() == reply
                        && navigation.load(Ordering::Acquire) == intent
                        && scope(&state.lock().unwrap().view, intent) == expected
                };

                let mut editor_conflict = false;
                if let Ok(permit) = ready.await {
                    let granted = window.upgrade().is_some_and(|ui| {
                        if !current(&ui) {
                            return false;
                        }
                        let view = state.lock().unwrap().view.clone();
                        let panel = ui.global::<RetainedDrafts>();
                        if !review(&view, &panel).is_some_and(|active| {
                            active.ticket.to_string() == ticket.as_str()
                                && matches!(active.content, Content::Ready(_))
                        }) {
                            return false;
                        }
                        if restore_editor_revision(&ui, &state, reply) != Some(revision) {
                            editor_conflict = true;
                            return false;
                        }
                        ui.global::<RetainedDrafts>().set_restore_writing(true);
                        true
                    });
                    let _ = permit.send(granted);
                }
                let status = complete.await.unwrap_or(RestoreStatus::Failed);
                let Some(ui) = window.upgrade() else { return };
                if !current(&ui) {
                    return;
                }
                let panel = ui.global::<RetainedDrafts>();
                if status == RestoreStatus::Restored {
                    if let Some(next) = revision.checked_add(1) {
                        panel.set_restored_revision(next.to_string().into());
                        let view = state.lock().unwrap().view.clone();
                        finish_restore(&ui, &view);
                        return;
                    }
                }
                panel.set_restore_writing(false);
                panel.set_restore_pending(false);
                panel.set_restore_status(match status {
                    _ if editor_conflict => 1,
                    RestoreStatus::Conflict => 1,
                    RestoreStatus::Unavailable => 3,
                    _ => 2,
                });
            },
            registration,
        ));
        if next.is_err() {
            panel.set_restore_pending(false);
            panel.set_restore_status(2);
            return false;
        }
        task.replace(Some(abort));
        true
    });
    restore_task
}

fn finish_restore(ui: &Postroom, view: &Snapshot) {
    let panel = ui.global::<RetainedDrafts>();
    if !panel.get_restore_pending()
        || !panel.get_restore_writing()
        || panel.get_restored_revision().is_empty()
        || panel.get_scope() != scope(view, view.intent)
    {
        return;
    }
    let reply = panel.get_reviewing_reply();
    let draft = if reply {
        &view.reply_draft
    } else {
        &view.draft
    };
    if draft.text.is_empty() || panel.get_restored_revision().as_str() != draft.edit.to_string() {
        return;
    }
    invalidate(ui);
    render(ui, view, view.intent);
    ui.invoke_focus_restored_draft(reply);
}

pub(crate) fn update_restore_editor(ui: &Postroom, state: &Ui, intent: u64) {
    let panel = ui.global::<RetainedDrafts>();
    if !panel.get_restore_mode() || !ui.get_retained_draft_open() {
        return;
    }
    let view = state.lock().unwrap().view.clone();
    if scope(&view, intent) != panel.get_scope() {
        return;
    }
    finish_restore(ui, &view);
    if !panel.get_restore_pending() && panel.get_phase() == 1 {
        panel.set_can_restore(
            restore_editor_revision(ui, state, panel.get_reviewing_reply()).is_some(),
        );
    }
}

pub(crate) fn wire(ui: &Postroom, state: &Ui, commands: &Sender, navigation: &Navigation) {
    let panel = ui.global::<RetainedDrafts>();
    let restore_task = wire_restore(ui, state, commands, navigation);
    let start_review = {
        let (window, state, commands, navigation) = (
            ui.as_weak(),
            state.clone(),
            commands.clone(),
            navigation.clone(),
        );
        move |reply: Option<bool>| {
            let Some(window) = window.upgrade() else {
                return false;
            };
            let panel = window.global::<RetainedDrafts>();
            let state = state.lock().unwrap();
            let view = &state.view;
            let current = scope(view, navigation.load(Ordering::Acquire));
            let available = match reply {
                Some(true) => view.retained_drafts.reply,
                Some(false) => view.retained_drafts.channel,
                None => view.retained_drafts.unavailable,
            };
            if current.is_empty()
                || !available
                || !panel.get_scope().is_empty()
                || (view.retained_drafts.review.is_some() && !review_was_dismissed(view, &panel))
            {
                return false;
            }
            let action = if let Some(reply) = reply {
                let Some(destination) = view.selection.destination(reply) else {
                    return false;
                };
                Action::Review(destination)
            } else {
                Action::ReviewUnavailable
            };
            if commands
                .send(Command::RetainedDraft(view.epoch, view.intent, action))
                .is_err()
            {
                return false;
            }
            panel.set_scope(current);
            panel.set_reviewing_reply(reply == Some(true));
            panel.set_reviewing_unavailable(reply.is_none());
            panel.set_phase(0);
            true
        }
    };
    panel.on_review({
        let start_review = start_review.clone();
        move |reply| start_review(Some(reply))
    });
    panel.on_review_unavailable(move || start_review(None));
    panel.on_finish({
        let (window, state, commands, navigation) = (
            ui.as_weak(),
            state.clone(),
            commands.clone(),
            navigation.clone(),
        );
        move |discard| {
            let Some(window) = window.upgrade() else {
                return;
            };
            let panel = window.global::<RetainedDrafts>();
            if panel.get_restore_writing() {
                return;
            }
            if !discard && panel.get_restore_mode() && panel.get_restore_pending() {
                if let Some(task) = restore_task.borrow_mut().take() {
                    task.abort();
                }
                let view = state.lock().unwrap().view.clone();
                let intent = navigation.load(Ordering::Acquire);
                let current = scope(&view, intent);
                let ticket = panel.get_ticket();
                let closing = review(&view, &panel).filter(|review| {
                    !current.is_empty()
                        && current == panel.get_scope()
                        && review.ticket.to_string() == ticket.as_str()
                });
                if let Some(review) = closing {
                    let _ = commands.send(Command::RetainedDraft(
                        view.epoch,
                        intent,
                        Action::Close(review.ticket),
                    ));
                }
                invalidate(&window);
                if closing.is_some() {
                    panel.set_dismissed_restore_scope(current);
                    panel.set_dismissed_restore_ticket(ticket);
                }
                render(&window, &view, intent);
                return;
            }
            panel.set_retiring(true);
            panel.set_restore_pending(false);
            let state = state.lock().unwrap();
            let view = &state.view;
            let current = scope(view, navigation.load(Ordering::Acquire));
            if current.is_empty() || current != panel.get_scope() {
                return;
            }
            if let Some(review) = review(view, &panel) {
                let ticket: SharedString = review.ticket.to_string().into();
                let action = if discard {
                    if panel.get_ticket() != ticket
                        || !matches!(
                            review.content,
                            Content::Ready(_) | Content::DiscardUnavailable
                        )
                    {
                        return;
                    }
                    Action::Discard(review.ticket)
                } else {
                    panel.set_ticket(ticket);
                    Action::Close(review.ticket)
                };
                let _ = commands.send(Command::RetainedDraft(view.epoch, view.intent, action));
            }
        }
    });
    let load_text = {
        let (window, state, navigation, commands) = (
            ui.as_weak(),
            state.clone(),
            navigation.clone(),
            commands.clone(),
        );
        move |copy: bool| {
            let Some(ui) = window.upgrade() else {
                return false;
            };
            let panel = ui.global::<RetainedDrafts>();
            let current_view = state.lock().unwrap().view.clone();
            let current_scope = scope(&current_view, navigation.load(Ordering::Acquire));
            if !ui.get_retained_draft_open()
                || panel.get_restore_mode()
                || panel.get_retiring()
                || current_scope.is_empty()
                || current_scope != panel.get_scope()
                || (copy
                    && (panel.get_copy_pending()
                        || panel.get_phase() != 1
                        || panel.get_body().is_empty()))
                || (!copy && (panel.get_preview_pending() || panel.get_phase() != 0))
            {
                return false;
            }
            let Some(review) = review(&current_view, &panel) else {
                return false;
            };
            let Content::Ready(preview) = review.content else {
                return false;
            };
            let review_ticket = panel.get_ticket();
            if review_ticket.as_str() != review.ticket.to_string() {
                return false;
            }
            let copy_ticket = if copy {
                let (reply, ticket) = oneshot::channel::<Option<TextTicket>>();
                if commands
                    .send(Command::RetainedDraft(
                        current_view.epoch,
                        current_view.intent,
                        Action::RequestCopy(review.ticket, reply),
                    ))
                    .is_err()
                {
                    return false;
                }
                panel.set_copy_pending(true);
                panel.set_copy_status(0);
                Some(ticket)
            } else {
                panel.set_preview_pending(true);
                None
            };
            let (window, navigation, commands) =
                (window.clone(), navigation.clone(), commands.clone());
            let (epoch, intent) = (current_view.epoch, current_view.intent);
            let panel_is_current = move |ui: &Postroom, panel: &RetainedDrafts<'_>| {
                ui.get_retained_draft_open()
                    && !panel.get_restore_mode()
                    && !panel.get_retiring()
                    && panel.get_scope() == current_scope
                    && panel.get_ticket() == review_ticket
                    && navigation.load(Ordering::Acquire) == intent
                    && if copy {
                        panel.get_copy_pending()
                    } else {
                        panel.get_preview_pending()
                    }
            };
            if slint::spawn_local(async move {
                // The first UI delivery contains only a ticket. Recheck the
                // active controller and its catalogue evidence after that hop.
                let ticket = match copy_ticket {
                    Some(reply) => reply.await.ok().flatten(),
                    None => Some(preview),
                };
                let Some(ui) = window.upgrade() else { return };
                if !panel_is_current(&ui, &ui.global::<RetainedDrafts>()) {
                    return;
                }
                drop(ui);
                let result = if let Some(ticket) = ticket {
                    let (reply, result) = oneshot::channel();
                    let use_for = if copy {
                        TextUse::Copy
                    } else {
                        TextUse::Preview
                    };
                    if commands
                        .send(Command::RetainedDraft(
                            epoch,
                            intent,
                            Action::ConsumeText(use_for, ticket, reply),
                        ))
                        .is_ok()
                    {
                        result.await.ok().flatten()
                    } else {
                        None
                    }
                } else {
                    None
                };
                let Some(ui) = window.upgrade() else { return };
                let panel = ui.global::<RetainedDrafts>();
                if !panel_is_current(&ui, &panel) {
                    return;
                }
                if copy {
                    let copied = result.is_some_and(|(permit, text)| {
                        permit.write_if_current(|| crate::rich_body::copy_to_clipboard(&text))
                    });
                    panel.set_copy_pending(false);
                    panel.set_copy_status(if copied { 1 } else { 2 });
                    if !copied {
                        panel.set_body(SharedString::default());
                        panel.set_phase(2);
                    }
                } else {
                    let displayed = result.is_some_and(|(permit, text)| {
                        permit.write_if_current(|| {
                            panel.set_body(text.into());
                            true
                        })
                    });
                    panel.set_preview_pending(false);
                    panel.set_phase(if displayed { 1 } else { 2 });
                }
            })
            .is_err()
            {
                panel.set_preview_pending(false);
                panel.set_copy_pending(false);
                return false;
            }
            true
        }
    };
    panel.on_load_preview({
        let load_text = load_text.clone();
        move || load_text(false)
    });
    panel.on_copy(move || load_text(true));
}

pub(crate) fn editor_writing(ui: &Postroom, reply: bool) -> bool {
    let panel = ui.global::<RetainedDrafts>();
    panel.get_restore_mode() && panel.get_restore_writing() && panel.get_reviewing_reply() == reply
}

pub(crate) fn invalidate(ui: &Postroom) {
    ui.invoke_close_retained_draft();
    let panel = ui.global::<RetainedDrafts>();
    panel.set_scope(SharedString::default());
    panel.set_ticket(SharedString::default());
    panel.set_retiring(false);
    panel.set_preview_pending(false);
    panel.set_copy_pending(false);
    panel.set_copy_status(0);
    panel.set_can_restore(false);
    panel.set_restore_pending(false);
    panel.set_restore_writing(false);
    panel.set_restore_status(0);
    panel.set_restored_revision(SharedString::default());
    panel.set_dismissed_restore_scope(SharedString::default());
    panel.set_dismissed_restore_ticket(SharedString::default());
    panel.set_body(SharedString::default());
    panel.set_phase(0);
    panel.set_channel(false);
    panel.set_reply(false);
    panel.set_unavailable(false);
    panel.set_reviewing_unavailable(false);
}

pub(crate) fn render(ui: &Postroom, view: &Snapshot, intent: u64) {
    let current = scope(view, intent);
    let panel = ui.global::<RetainedDrafts>();
    if panel.get_restore_mode() {
        panel.set_body(SharedString::default());
        panel.set_copy_pending(false);
        panel.set_preview_pending(false);
    }
    if current.is_empty() || (!panel.get_scope().is_empty() && current != panel.get_scope()) {
        invalidate(ui);
    } else if !panel.get_scope().is_empty() {
        render_review(ui, view, &panel);
    }
    panel.set_channel(!current.is_empty() && view.retained_drafts.channel);
    panel.set_reply(!current.is_empty() && view.retained_drafts.reply);
    panel.set_unavailable(!current.is_empty() && view.retained_drafts.unavailable);
}

fn render_review(ui: &Postroom, view: &Snapshot, panel: &RetainedDrafts<'_>) {
    if let Some(review) = review(view, panel) {
        let ticket: SharedString = review.ticket.to_string().into();
        if !panel.get_ticket().is_empty() && panel.get_ticket() != ticket {
            invalidate(ui);
            return;
        }
        if panel.get_retiring() {
            if panel.get_ticket().is_empty() {
                // Close was requested before the controller assigned its ticket.
                panel.invoke_finish(false);
            }
        } else {
            panel.set_ticket(ticket);
            match review.content {
                Content::Ready(_) if panel.get_restore_mode() => panel.set_phase(1),
                Content::Ready(_) => {
                    if panel.get_phase() == 0
                        && !panel.get_preview_pending()
                        && !panel.invoke_load_preview()
                    {
                        panel.set_phase(2);
                    }
                }
                content => {
                    panel.set_preview_pending(false);
                    panel.set_copy_pending(false);
                    panel.set_body(SharedString::default());
                    panel.set_phase(match content {
                        Content::Checking => 0,
                        Content::DiscardUnavailable => 3,
                        _ => 2,
                    });
                }
            }
        }
    } else if (!panel.get_restore_pending()
        || !ui.get_retained_draft_open()
        || panel.get_retiring())
        && (!panel.get_ticket().is_empty()
            || !(if panel.get_reviewing_unavailable() {
                view.retained_drafts.unavailable
            } else if panel.get_reviewing_reply() {
                view.retained_drafts.reply
            } else {
                view.retained_drafts.channel
            }))
    {
        invalidate(ui);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{controller::retained_drafts::Panel, workspace::Selection};
    use i_slint_backend_testing::{ElementHandle, init_no_event_loop, mock_elapsed_time};
    use slint::{
        PhysicalSize,
        platform::{Key, WindowEvent},
    };
    use std::{sync::Arc, time::Duration};

    #[test]
    fn retained_restore_handshake_checks_channel_and_reply_editor_at_write_time() {
        run_restore_handshake(false);
    }

    #[test]
    fn retained_restore_close_can_retry_without_navigation() {
        run_restore_handshake(true);
    }

    fn run_restore_handshake(reopen: bool) {
        use futures_util::FutureExt;

        use std::{
            cell::RefCell,
            panic::{AssertUnwindSafe, resume_unwind},
            rc::Rc,
        };

        if !crate::slint_event_loop_test::enter() {
            return;
        }
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let _entered = runtime.enter();
        let completed = Rc::new(RefCell::new(None));
        let result = completed.clone();
        slint::spawn_local(async move {
            let outcome = AssertUnwindSafe(tokio::time::timeout(Duration::from_secs(8), async {
                for reply in [false, true] {
                    check_restore_handshake(reply, reopen).await;
                }
            }))
            .catch_unwind()
            .await;
            result.replace(Some(outcome));
            slint::quit_event_loop().unwrap();
        })
        .unwrap();
        slint::run_event_loop_until_quit().unwrap();
        match completed.borrow_mut().take().unwrap() {
            Ok(result) => result.expect("retained restore handshake did not finish"),
            Err(panic) => resume_unwind(panic),
        }
    }

    async fn check_restore_handshake(reply: bool, reopen: bool) {
        use crate::workspace::Draft;

        let ui = Postroom::new().unwrap();
        ui.window().set_size(PhysicalSize::new(1200, 740));
        ui.set_signed_in(true);
        ui.set_selected_team("team".into());
        ui.set_selected_room("room".into());
        ui.set_thread_root("thread".into());
        ui.set_thread_parent(crate::PostRow {
            id: "thread".into(),
            ..Default::default()
        });
        ui.show().unwrap();
        ui.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));

        let state = Ui::default();
        let navigation = Navigation::default();
        let (commands, mut queue) = tokio::sync::mpsc::unbounded_channel();
        wire(&ui, &state, &commands, &navigation);
        let panel = ui.global::<RetainedDrafts>();
        panel.set_restore_mode(true);
        let mut view = Snapshot {
            epoch: 5,
            signed_in: true,
            selection: Selection {
                team: "team".into(),
                room: Some("room".into()),
                root: Some("thread".into()),
                ..Default::default()
            },
            retained_drafts: Panel {
                channel: true,
                reply: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let draw = |view: &Snapshot| {
            state.lock().unwrap().view = Arc::new(view.clone());
            ui.set_draft(view.draft.text.as_str().into());
            ui.set_reply_draft(view.reply_draft.text.as_str().into());
            render(&ui, view, 0);
            update_restore_editor(&ui, &state, 0);
            mock_elapsed_time(Duration::from_millis(32));
        };
        draw(&view);
        ui.invoke_review_retained_draft(reply);
        let destination = view.selection.destination(reply).unwrap();
        assert!(
            matches!(queue.try_recv(), Ok(Command::RetainedDraft(5, 0, Action::Review(key))) if key == destination)
        );
        view.retained_drafts.review = Some(ReviewView {
            ticket: 7,
            destination: Some(destination.clone()),
            content: Content::Ready(TextTicket::issue()),
        });
        draw(&view);
        assert!(panel.get_can_restore());

        let request = |queue: &mut tokio::sync::mpsc::UnboundedReceiver<Command>,
                       expected_ticket| {
            assert!(panel.invoke_restore());
            assert!(panel.get_restore_pending());
            assert!(!panel.get_restore_writing());
            let Ok(Command::RetainedDraft(
                5,
                0,
                Action::Restore {
                    review,
                    editor_revision: 0,
                    before_write,
                    reply: completion,
                },
            )) = queue.try_recv()
            else {
                panic!("the restore callback did not send the scoped controller command");
            };
            assert_eq!(review, expected_ticket);
            (before_write, completion)
        };
        let wait_until = async |ready: &dyn Fn() -> bool| {
            while !ready() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let ticket = if reopen {
            let (late_permit, late_result) = request(&mut queue, 7);
            panel.invoke_finish(false);
            ui.invoke_close_retained_draft();
            assert!(!panel.get_restore_pending());
            assert!(panel.get_scope().is_empty());
            assert!(matches!(
                queue.try_recv(),
                Ok(Command::RetainedDraft(5, 0, Action::Close(7)))
            ));

            // Deliberately keep the old review snapshot until the second open
            // has happened. The command queue orders Close before Review.
            ui.invoke_review_retained_draft(reply);
            assert!(ui.get_retained_draft_open());
            assert!(
                matches!(queue.try_recv(), Ok(Command::RetainedDraft(5, 0, Action::Review(key))) if key == destination)
            );
            draw(&view);
            assert!(panel.get_ticket().is_empty());
            assert_eq!(panel.get_phase(), 0);
            view.retained_drafts.review.as_mut().unwrap().ticket = 8;
            draw(&view);
            assert_eq!(panel.get_ticket().as_str(), "8");

            let (before_write, completion) = request(&mut queue, 8);
            let (permit, grant) = oneshot::channel();
            if late_permit.send(permit).is_ok() {
                assert_ne!(grant.await.ok(), Some(true));
            }
            let _ = late_result.send(RestoreStatus::Unavailable);
            assert!(panel.get_restore_pending());
            assert!(!panel.get_restore_writing());
            assert_eq!(panel.get_ticket().as_str(), "8");

            let (permit, grant) = oneshot::channel();
            before_write.send(permit).unwrap();
            assert!(grant.await.unwrap());
            assert!(editor_writing(&ui, reply));
            completion.send(RestoreStatus::Failed).unwrap();
            wait_until(&|| !panel.get_restore_pending()).await;
            assert_eq!(panel.get_restore_status(), 2);
            8
        } else {
            7
        };
        let (before_write, completion) = request(&mut queue, ticket);
        let editor = restore_editor_item(&ui, reply)
            .unwrap()
            .downcast::<TextInput>()
            .unwrap();
        let preedit = TextInput::FIELD_OFFSETS
            .preedit_text()
            .apply_pin(editor.as_pin_ref());
        preedit.set("にほ".into());
        let (permit, grant) = oneshot::channel();
        before_write.send(permit).unwrap();
        assert!(!grant.await.unwrap());
        assert!(!panel.get_restore_writing());
        completion.send(RestoreStatus::Unavailable).unwrap();
        wait_until(&|| !panel.get_restore_pending()).await;
        assert_eq!(panel.get_restore_status(), 1);

        preedit.set("".into());
        state.lock().unwrap().pending.insert(
            destination.clone(),
            Draft {
                edit: 1,
                text: String::new(),
            },
        );
        assert!(!panel.invoke_restore());
        state.lock().unwrap().pending.remove(&destination);
        let (before_write, completion) = request(&mut queue, ticket);
        let (permit, grant) = oneshot::channel();
        before_write.send(permit).unwrap();
        assert!(grant.await.unwrap());
        assert!(editor_writing(&ui, reply));
        assert!(!editor_writing(&ui, !reply));
        completion.send(RestoreStatus::Restored).unwrap();
        wait_until(&|| !panel.get_restored_revision().is_empty()).await;
        assert!(editor_writing(&ui, reply));

        view.retained_drafts.review = None;
        let restored = Draft {
            text: "restored fixture".into(),
            edit: 1,
        };
        if reply {
            view.reply_draft = restored;
        } else {
            view.draft = restored;
        }
        draw(&view);
        assert!(!panel.get_restore_writing());
        assert!(!ui.get_retained_draft_open());
        assert!(panel.get_body().is_empty());
        assert_eq!(
            if reply {
                ui.get_reply_draft()
            } else {
                ui.get_draft()
            }
            .as_str(),
            "restored fixture"
        );
        let focused = WindowInner::from_pub(ui.window())
            .focus_item
            .borrow()
            .upgrade()
            .unwrap();
        assert_eq!(
            focused
                .accessible_string_property(AccessibleStringProperty::Id)
                .as_deref(),
            Some(if reply {
                "reply-draft-editor"
            } else {
                "channel-draft-editor"
            })
        );
        ui.hide().unwrap();
    }

    #[test]
    fn retained_restore_mode_does_not_request_preview_or_copy() {
        init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.set_signed_in(true);
        ui.set_selected_team("team".into());
        ui.set_selected_room("room".into());
        ui.show().unwrap();
        let state = Ui::default();
        let navigation = Navigation::default();
        let (commands, mut queue) = tokio::sync::mpsc::unbounded_channel();
        wire(&ui, &state, &commands, &navigation);
        let panel = ui.global::<RetainedDrafts>();
        panel.set_restore_mode(true);
        let mut view = Snapshot {
            signed_in: true,
            selection: Selection {
                team: "team".into(),
                room: Some("room".into()),
                ..Default::default()
            },
            retained_drafts: Panel {
                channel: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let draw = |view: &Snapshot| {
            state.lock().unwrap().view = Arc::new(view.clone());
            render(&ui, view, navigation.load(Ordering::Acquire));
            mock_elapsed_time(Duration::from_millis(32));
        };
        draw(&view);
        ui.invoke_review_retained_draft(false);
        assert!(matches!(
            queue.try_recv(),
            Ok(Command::RetainedDraft(_, _, Action::Review(_)))
        ));
        panel.set_body("synthetic text from a previous mode".into());
        view.retained_drafts.review = Some(ReviewView {
            ticket: 7,
            destination: view.selection.destination(false),
            content: Content::Ready(TextTicket::issue()),
        });
        draw(&view);
        assert_eq!(panel.get_phase(), 1);
        assert!(panel.get_body().is_empty());
        assert!(!panel.invoke_load_preview());
        assert!(!panel.invoke_copy());
        assert!(queue.try_recv().is_err());
        ui.hide().unwrap();
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for rendered retained draft controls"]
    fn retained_restore_panel_shows_conflict_and_keeps_focus_at_compact_size() {
        use std::{cell::Cell, rc::Rc};

        init_no_event_loop();
        for (language, restore, conflict, close, channel, thread) in [
            (
                "en",
                "Restore to editor",
                "Restore requires an empty editor with no pending changes. Neither draft was changed.",
                "Close retained draft",
                "Retained channel draft",
                "Retained reply draft",
            ),
            (
                "ru",
                "Восстановить в редактор",
                "Для восстановления нужен пустой редактор без незавершённых изменений. Ни один черновик не изменён.",
                "Закрыть черновик из прошлой сессии",
                "Черновик сообщения из прошлой сессии",
                "Черновик ответа из прошлой сессии",
            ),
        ] {
            for reply in [false, true] {
                let ui = Postroom::new().unwrap();
                slint::select_bundled_translation(language)
                    .expect("Postroom must bundle the selected retained draft language");
                ui.window().set_size(PhysicalSize::new(640, 500));
                ui.show().unwrap();
                ui.window()
                    .dispatch_event(WindowEvent::WindowActiveChanged(true));
                ui.set_signed_in(true);
                ui.set_selected_team("team".into());
                ui.set_selected_room("room".into());
                if reply {
                    ui.set_thread_root("thread".into());
                    ui.set_thread_parent(crate::PostRow {
                        id: "thread".into(),
                        ..Default::default()
                    });
                }
                let set_text = |text: &str| {
                    if reply {
                        ui.set_reply_draft(text.into());
                    } else {
                        ui.set_draft(text.into());
                    }
                };
                let set_uploading = |value| {
                    if reply {
                        ui.set_reply_uploading(value);
                    } else {
                        ui.set_draft_uploading(value);
                    }
                };
                set_text("existing editor text");
                let frame = || mock_elapsed_time(Duration::from_millis(32));
                frame();
                let panel = ui.global::<RetainedDrafts>();
                panel.set_restore_mode(true);
                panel.set_reviewing_reply(reply);
                panel.on_review(move |requested| requested == reply);
                panel.set_phase(1);
                panel.set_can_restore(true);
                panel.set_restore_status(1);
                ui.invoke_review_retained_draft(reply);
                frame();

                let label = |text| {
                    ElementHandle::find_by_accessible_label(&ui, text)
                        .next()
                        .unwrap()
                };
                let focused = |property| {
                    WindowInner::from_pub(ui.window())
                        .focus_item
                        .borrow()
                        .upgrade()
                        .unwrap()
                        .accessible_string_property(property)
                };
                let press = |text: SharedString| {
                    ui.window()
                        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
                    ui.window()
                        .dispatch_event(WindowEvent::KeyReleased { text });
                    frame();
                };
                for item in [
                    label(if reply { thread } else { channel }),
                    label(conflict),
                    label(restore),
                    label(close),
                ] {
                    let position = item.absolute_position();
                    assert!(item.size().height > 0. && position.y >= 0.);
                    assert!(position.y + item.size().height <= 500.);
                }
                assert_eq!(label(restore).accessible_enabled(), Some(false));
                assert_eq!(
                    focused(AccessibleStringProperty::Label).as_deref(),
                    Some(close)
                );
                assert_eq!(
                    if reply {
                        ui.get_reply_draft()
                    } else {
                        ui.get_draft()
                    }
                    .as_str(),
                    "existing editor text"
                );

                let restores = Rc::new(Cell::new(0));
                let count = restores.clone();
                panel.on_restore(move || {
                    count.set(count.get() + 1);
                    true
                });
                panel.set_restore_status(0);
                set_text("");
                set_uploading(true);
                frame();
                assert_eq!(label(restore).accessible_enabled(), Some(false));
                set_uploading(false);
                frame();
                press(Key::Tab.into());
                assert_eq!(
                    focused(AccessibleStringProperty::Label).as_deref(),
                    Some(restore)
                );
                press(Key::Return.into());
                assert_eq!(restores.get(), 1);
                panel.set_restore_writing(true);
                press(Key::Escape.into());
                assert!(ui.get_retained_draft_open());
                assert_eq!(label(restore).accessible_enabled(), Some(false));

                panel.set_restore_writing(false);
                panel.set_restore_pending(true);
                press(Key::Escape.into());
                assert!(!ui.get_retained_draft_open());
                panel.set_restore_pending(false);
                ui.invoke_review_retained_draft(reply);
                ui.invoke_focus_restored_draft(reply);
                frame();
                assert!(!ui.get_retained_draft_open());
                assert_eq!(
                    focused(AccessibleStringProperty::Id).as_deref(),
                    Some(if reply {
                        "reply-draft-editor"
                    } else {
                        "channel-draft-editor"
                    })
                );
                ui.hide().unwrap();
            }
        }
        slint::select_bundled_translation("en").unwrap();
    }

    #[test]
    fn queued_ready_does_not_render_after_external_sign_out() {
        exercise_delivery(false, true);
    }

    #[test]
    fn queued_copy_does_not_write_after_external_sign_out() {
        exercise_delivery(true, true);
    }

    #[test]
    fn confirmed_delivery_reviews_and_copies_exact_held_text() {
        exercise_delivery(true, false);
    }

    fn exercise_delivery(copy: bool, sign_out: bool) {
        use crate::controller::retained_drafts::tests::RetainedDeliveryFixture;

        use i_slint_core::{platform::Clipboard, with_existing_context};

        if !crate::slint_event_loop_test::enter() {
            return;
        }
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let _runtime = runtime.enter();
        let done = std::rc::Rc::new(std::cell::Cell::new(false));
        let completed = done.clone();
        slint::spawn_local(async move {
            let result = tokio::time::timeout(Duration::from_secs(10), async {
                let mut fixture = RetainedDeliveryFixture::new().await;
                let ready = fixture.ready().await;
                let ui = Postroom::new().unwrap();
                let state = Ui::default();
                let navigation = Navigation::default();
                let (commands, mut queue) = tokio::sync::mpsc::unbounded_channel();
                wire(&ui, &state, &commands, &navigation);
                ui.set_signed_in(true);
                ui.set_selected_team("team".into());
                ui.set_selected_room("room".into());
                ui.show().unwrap();
                let panel = ui.global::<RetainedDrafts>();
                let mut view = Snapshot {
                    epoch: 2,
                    signed_in: true,
                    selection: Selection {
                        room: Some("room".into()),
                        ..Default::default()
                    },
                    retained_drafts: Panel {
                        channel: true,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                state.lock().unwrap().view = Arc::new(view.clone());
                render(&ui, &view, 0);
                ui.invoke_review_retained_draft(false);
                assert!(ui.get_retained_draft_open());
                assert!(matches!(
                    queue.recv().await,
                    Some(Command::RetainedDraft(_, _, Action::Review(_)))
                ));
                assert!(panel.get_body().is_empty());

                // The Ready snapshot was issued while the session was valid.
                if !copy && sign_out {
                    fixture.sign_out_in_other_instance().await;
                }
                view.retained_drafts = ready;
                state.lock().unwrap().view = Arc::new(view.clone());
                render(&ui, &view, 0);
                assert!(panel.get_preview_pending());
                assert!(panel.get_body().is_empty());
                let command = queue.recv().await.unwrap();
                assert!(matches!(
                    &command,
                    Command::RetainedDraft(_, _, Action::ConsumeText(..))
                ));
                fixture.command(command).await;
                while panel.get_preview_pending() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }

                if !copy {
                    assert_eq!(panel.get_phase(), 2);
                    assert!(panel.get_body().is_empty());
                    ui.hide().unwrap();
                    return;
                }

                assert_eq!(panel.get_body(), "held input");
                assert!(crate::rich_body::copy_to_clipboard(
                    "fixture clipboard before copy"
                ));
                assert!(panel.invoke_copy());
                let Some(Command::RetainedDraft(
                    epoch,
                    intent,
                    Action::RequestCopy(review, deliver),
                )) = queue.recv().await
                else {
                    panic!("expected an opaque copy ticket request");
                };
                let (hold, held) = oneshot::channel();
                fixture
                    .command(Command::RetainedDraft(
                        epoch,
                        intent,
                        Action::RequestCopy(review, hold),
                    ))
                    .await;
                let ticket = held.await.unwrap();
                assert!(ticket.is_some());
                if sign_out {
                    fixture.sign_out_in_other_instance().await;
                }
                deliver.send(ticket).unwrap();
                let command = queue.recv().await.unwrap();
                assert!(matches!(
                    &command,
                    Command::RetainedDraft(_, _, Action::ConsumeText(..))
                ));
                fixture.command(command).await;
                while panel.get_copy_pending() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                let clipboard = with_existing_context(|context| {
                    context
                        .platform()
                        .clipboard_text(Clipboard::DefaultClipboard)
                })
                .expect("the Slint clipboard context must be available");
                if sign_out {
                    assert_eq!(panel.get_copy_status(), 2);
                    assert!(panel.get_body().is_empty());
                    assert!(clipboard.as_deref() == Some("fixture clipboard before copy"));
                } else {
                    assert_eq!(panel.get_copy_status(), 1);
                    assert!(clipboard.as_deref() == Some("held input"));
                }
                ui.hide().unwrap();
            })
            .await;
            completed.set(result.is_ok());
            slint::quit_event_loop().unwrap();
        })
        .unwrap();
        slint::run_event_loop_until_quit().unwrap();
        assert!(done.get(), "retained text exchange timed out");
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 for accessible controls"]
    fn compact_review_requires_confirmation_and_retires_on_navigation() {
        init_no_event_loop();
        let ui = Postroom::new().unwrap();
        slint::select_bundled_translation("en").unwrap();
        ui.window().set_size(PhysicalSize::new(640, 500));
        ui.set_signed_in(true);
        ui.set_selected_team("team".into());
        ui.set_selected_room("room".into());
        ui.set_draft("current editor".into());
        ui.show().unwrap();
        ui.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        let state = Ui::default();
        let navigation = Navigation::default();
        let (commands, mut queue) = tokio::sync::mpsc::unbounded_channel();
        wire(&ui, &state, &commands, &navigation);
        let window = ui.as_weak();
        ui.global::<RetainedDrafts>().on_load_preview(move || {
            let Some(ui) = window.upgrade() else {
                return false;
            };
            let panel = ui.global::<RetainedDrafts>();
            panel.set_body("held text".repeat(300).into());
            panel.set_phase(1);
            true
        });
        let mut view = Snapshot {
            epoch: 2,
            signed_in: true,
            selection: Selection {
                team: "team".into(),
                room: Some("room".into()),
                ..Default::default()
            },
            retained_drafts: Panel {
                channel: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let draw = |view: &Snapshot| {
            state.lock().unwrap().view = Arc::new(view.clone());
            render(&ui, view, navigation.load(Ordering::Acquire));
            mock_elapsed_time(Duration::from_millis(32));
        };
        let button = |label| {
            ElementHandle::find_by_accessible_label(&ui, label)
                .next()
                .unwrap()
        };
        let click = |label| button(label).invoke_accessible_default_action();
        let panel = ui.global::<RetainedDrafts>();
        draw(&view);

        click("Review retained draft");
        assert!(
            matches!(queue.try_recv(), Ok(Command::RetainedDraft(2, 0, Action::Review(dest))) if dest == view.selection.destination(false).unwrap())
        );
        assert!(ui.get_retained_draft_open());
        assert!(!panel.invoke_copy());
        assert!(panel.get_body().is_empty());
        view.retained_drafts.review = Some(ReviewView {
            ticket: 7,
            destination: view.selection.destination(false),
            content: Content::Ready(TextTicket::issue()),
        });
        draw(&view);
        assert!(panel.get_body().as_str().starts_with("held text"));
        let discard = button("Discard…");
        let position = discard.absolute_position();
        assert!(position.y >= 0. && position.y + discard.size().height <= 500.);
        click("Discard…");
        assert!(queue.try_recv().is_err());
        click("Cancel");
        assert!(ui.get_retained_draft_open());
        assert!(queue.try_recv().is_err());

        ui.window().dispatch_event(WindowEvent::KeyPressed {
            text: Key::Escape.into(),
        });
        ui.window().dispatch_event(WindowEvent::KeyReleased {
            text: Key::Escape.into(),
        });
        assert!(matches!(
            queue.try_recv(),
            Ok(Command::RetainedDraft(2, 0, Action::Close(7)))
        ));
        assert!(!ui.get_retained_draft_open());
        let focused = i_slint_core::window::WindowInner::from_pub(ui.window())
            .focus_item
            .borrow()
            .upgrade()
            .unwrap();
        assert_eq!(
            focused
                .accessible_string_property(
                    i_slint_core::accessibility::AccessibleStringProperty::Label
                )
                .unwrap(),
            "Review retained draft"
        );

        view.retained_drafts.review = None;
        draw(&view);
        click("Review retained draft");
        assert!(matches!(
            queue.try_recv(),
            Ok(Command::RetainedDraft(2, 0, Action::Review(_)))
        ));
        view.retained_drafts.review = Some(ReviewView {
            ticket: 8,
            destination: view.selection.destination(false),
            content: Content::Ready(TextTicket::issue()),
        });
        draw(&view);
        click("Discard…");
        navigation.store(1, Ordering::Release);
        assert!(!panel.invoke_copy());
        click("Confirm discard");
        assert!(queue.try_recv().is_err());
        draw(&view);
        assert!(panel.get_body().is_empty());
        assert!(!ui.get_retained_draft_open());

        view.intent = 1;
        view.epoch = 3;
        view.retained_drafts.review = None;
        draw(&view);
        click("Review retained draft");
        assert!(matches!(
            queue.try_recv(),
            Ok(Command::RetainedDraft(3, 1, Action::Review(_)))
        ));
        view.retained_drafts.review = Some(ReviewView {
            ticket: 1,
            destination: view.selection.destination(false),
            content: Content::Ready(TextTicket::issue()),
        });
        draw(&view);
        click("Discard…");
        click("Confirm discard");
        assert!(matches!(
            queue.try_recv(),
            Ok(Command::RetainedDraft(3, 1, Action::Discard(1)))
        ));
        assert!(!ui.get_retained_draft_open());
        assert!(panel.get_body().is_empty());
        assert_eq!(ui.get_draft(), "current editor");

        view.retained_drafts.channel = false;
        view.retained_drafts.unavailable = true;
        view.retained_drafts.review = None;
        draw(&view);
        ui.global::<crate::Drafts>().set_visible(true);
        mock_elapsed_time(Duration::from_millis(32));
        click("Check unavailable retained drafts");
        assert!(matches!(
            queue.try_recv(),
            Ok(Command::RetainedDraft(3, 1, Action::ReviewUnavailable))
        ));
        assert!(ui.get_retained_draft_open());
        view.retained_drafts.review = Some(ReviewView {
            ticket: 2,
            destination: None,
            content: Content::DiscardUnavailable,
        });
        draw(&view);
        assert!(!panel.invoke_copy());
        assert!(panel.get_body().is_empty());
        click("Discard…");
        assert!(queue.try_recv().is_err());
        click("Confirm discard");
        assert!(matches!(
            queue.try_recv(),
            Ok(Command::RetainedDraft(3, 1, Action::Discard(2)))
        ));
        assert!(!ui.get_retained_draft_open());
        assert!(ui.global::<crate::Drafts>().get_visible());
        ui.hide().unwrap();
    }
}
