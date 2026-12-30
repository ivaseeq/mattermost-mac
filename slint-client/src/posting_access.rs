use crate::controller::{
    Command, Snapshot,
    posting_access::{Address, Visibility},
};
use crate::{Postroom, Sender, Ui};
use mm_client::PostingRestriction;

pub(crate) fn wire(ui: &Postroom, state: &Ui, commands: &Sender, visibility: &Visibility) {
    let visible = visibility.clone();
    ui.on_posting_surface_changed(move || visible.clear());
    let (state, commands) = (state.clone(), commands.clone());
    ui.on_refresh_posting(move || {
        let view = &state.lock().unwrap().view;
        let _ = commands.send(Command::RefreshPosting(Address::from_view(view)));
    });
}

fn label(restriction: Option<PostingRestriction>) -> &'static str {
    match restriction {
        Some(PostingRestriction::ArchivedChannel) => "archived",
        Some(PostingRestriction::NoRoleGrant) => "permission",
        Some(PostingRestriction::InvalidReplyRoot) => "thread",
        Some(PostingRestriction::BurnOnReadRoot) => "burn-on-read",
        None => "",
    }
}

pub(crate) fn render(ui: &Postroom, view: &Snapshot, old: &Snapshot) {
    if view.posting.channel != old.posting.channel {
        ui.set_channel_posting_restriction(label(view.posting.channel).into());
    }
    if view.posting.reply != old.posting.reply {
        ui.set_reply_posting_restriction(label(view.posting.reply).into());
    }
}

#[cfg(test)]
mod tests;
