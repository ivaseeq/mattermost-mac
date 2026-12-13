use crate::controller::sidebar_categories::Action;
use crate::controller::{Command, RoomLine, Snapshot};
use crate::{CategoryEntry, CategoryOption, Postroom, Sender, SidebarCategoryPanel, Ui};
use mm_client::{SidebarCategory, SidebarCategoryChange};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::collections::{HashMap, HashSet};

pub(crate) fn wire(ui: &Postroom, state: &Ui, commands: &Sender) {
    ui.global::<SidebarCategoryPanel>()
        .on_find_choice(|choices, id| {
            choices
                .iter()
                .find(|choice| choice.id == id)
                .unwrap_or_default()
        });
    let state = state.clone();
    let commands = commands.clone();
    ui.global::<SidebarCategoryPanel>()
        .on_action(move |action, id, value, stamp| {
            let view = &state.lock().unwrap().view;
            let action = match action.as_str() {
                "open" => Action::Open,
                "close" => Action::Close,
                "refresh" => Action::Refresh,
                operation => {
                    let Ok(revision) = stamp.parse() else {
                        return;
                    };
                    let change = match operation {
                        "create" => SidebarCategoryChange::Create { name: value.into() },
                        "rename" => SidebarCategoryChange::Rename {
                            id: id.into(),
                            name: value.into(),
                        },
                        "delete" => SidebarCategoryChange::Delete { id: id.into() },
                        "collapse" => SidebarCategoryChange::SetCollapsed {
                            id: id.into(),
                            collapsed: value.as_str() == "true",
                        },
                        "move" => SidebarCategoryChange::MoveChannel {
                            channel_id: value.into(),
                            destination_id: id.into(),
                        },
                        "up" | "down" => {
                            let direction = if operation == "up" { -1 } else { 1 };
                            let _ = commands.send(Command::SidebarCategories(
                                view.epoch,
                                view.selection.team.clone(),
                                Action::Adjacent(revision, id.into(), direction),
                            ));
                            return;
                        }
                        _ => return,
                    };
                    Action::Change(revision, change)
                }
            };
            let _ = commands.send(Command::SidebarCategories(
                view.epoch,
                view.selection.team.clone(),
                action,
            ));
        });
}

fn can_collapse(row: &SidebarCategory) -> bool {
    row.kind == "custom"
        || matches!(
            row.kind.as_str(),
            "favorites" | "channels" | "direct_messages"
        ) && row.channel_ids.is_empty()
}

fn shown_collapsed(row: &SidebarCategory) -> bool {
    // A nonempty system category has no safe disclosure write. Keep its
    // member rows reachable instead of honoring an unchangeable collapse.
    row.collapsed && can_collapse(row)
}

fn group_move_allowed(source: &SidebarCategory, dest: &SidebarCategory) -> bool {
    source.id != dest.id
        && source.muted == dest.muted
        && (source.kind == "custom" || source.kind == "channels" && source.channel_ids.len() == 1)
        && (dest.kind == "custom" || dest.kind == "channels" && dest.channel_ids.is_empty())
}

#[derive(PartialEq)]
enum Line<'a> {
    Heading {
        category: &'a SidebarCategory,
        unread: i32,
        mentions: i32,
    },
    Room {
        room: &'a RoomLine,
        favorite: bool,
    },
}

fn grouped<'a>(
    rows: &'a [SidebarCategory],
    rooms: &'a [RoomLine],
    favorites: &[String],
    denied: &HashMap<String, String>,
) -> Vec<Line<'a>> {
    // The existing directory is the only source of channel rows. Categories
    // can describe stale memberships and never authorize a channel by ID.
    if !rows.iter().any(|row| row.kind == "custom") {
        return Vec::new();
    }
    let allowed: HashMap<_, _> = rooms
        .iter()
        .filter(|room| !denied.contains_key(&room.id))
        .map(|room| (room.id.as_str(), room))
        .collect();
    let find = |kind| rows.iter().position(|row| row.kind == kind);
    let (Some(favorites_group), Some(channels_group), Some(dm_group)) =
        (find("favorites"), find("channels"), find("direct_messages"))
    else {
        return Vec::new();
    };
    // Prefer an expanded group so a duplicate remains reachable if only one
    // of its groups is collapsed. Favorites owns otherwise equivalent rows.
    let rank = |index: usize| (!shown_collapsed(&rows[index]), index == favorites_group);
    let mut placement = HashMap::with_capacity(rooms.len());
    for (index, category) in rows.iter().enumerate() {
        for id in &category.channel_ids {
            if allowed.contains_key(id.as_str())
                && placement
                    .get(id.as_str())
                    .is_none_or(|old| rank(index) > rank(*old))
            {
                placement.insert(id.as_str(), index);
            }
        }
    }
    let mut favorite_ids: HashSet<_> = favorites.iter().map(String::as_str).collect();
    favorite_ids.extend(rows[favorites_group].channel_ids.iter().map(String::as_str));
    let mut groups: Vec<Vec<_>> = rows
        .iter()
        .map(|row| {
            let mut seen = HashSet::new();
            row.channel_ids
                .iter()
                .filter_map(|id| {
                    let room = allowed.get(id.as_str())?;
                    seen.insert(room.id.as_str()).then_some(*room)
                })
                .collect()
        })
        .collect();
    for room in rooms {
        if !denied.contains_key(&room.id) && !placement.contains_key(room.id.as_str()) {
            let index = if favorite_ids.contains(room.id.as_str()) {
                favorites_group
            } else if room.direct {
                dm_group
            } else {
                channels_group
            };
            placement.insert(room.id.as_str(), index);
            groups[index].push(room);
        }
    }

    let mut lines = Vec::with_capacity(rooms.len() + rows.len());
    for (index, (category, members)) in rows.iter().zip(groups).enumerate() {
        let (unread, mentions) = members
            .iter()
            .fold((0i32, 0i32), |(unread, mentions), room| {
                (
                    unread.saturating_add(room.unread),
                    mentions.saturating_add(room.mentions),
                )
            });
        lines.push(Line::Heading {
            category,
            unread,
            mentions,
        });
        if !shown_collapsed(category) {
            lines.extend(
                members
                    .into_iter()
                    .filter(|room| placement.get(room.id.as_str()) == Some(&index))
                    .map(|room| Line::Room {
                        room,
                        favorite: favorite_ids.contains(room.id.as_str()),
                    }),
            );
        }
    }
    lines
}

fn active_rows(view: &Snapshot) -> &[SidebarCategory] {
    let panel = &view.sidebar_categories;
    if view.signed_in && panel.available && panel.team == view.selection.team {
        panel.rows.as_slice()
    } else {
        &[]
    }
}

pub(crate) fn close(ui: &Postroom) {
    ui.global::<SidebarCategoryPanel>().set_open(false);
}

pub(crate) fn render(ui: &Postroom, view: &Snapshot, old: &Snapshot, pending: bool) {
    let panel = ui.global::<SidebarCategoryPanel>();
    let state = &view.sidebar_categories;
    let rows = active_rows(view);
    let before = active_rows(old);
    let same_data = rows == before;
    if !same_data
        || view.rooms != old.rooms
        || view.favorites != old.favorites
        || view.denied_rooms != old.denied_rooms
    {
        let lines = grouped(rows, &view.rooms, &view.favorites, &view.denied_rooms);
        let previous = grouped(before, &old.rooms, &old.favorites, &old.denied_rooms);
        let model = panel.get_entries();
        if model
            .as_any()
            .downcast_ref::<VecModel<CategoryEntry>>()
            .is_none()
        {
            panel.set_entries(ModelRc::new(VecModel::<CategoryEntry>::default()));
        }
        crate::update_rows(panel.get_entries(), &previous, &lines, |line| match line {
            Line::Heading {
                category,
                unread,
                mentions,
            } => CategoryEntry {
                heading: true,
                id: category.id.as_str().into(),
                text: category.display_name.as_str().into(),
                kind: category.kind.as_str().into(),
                collapsed: shown_collapsed(category),
                can_collapse: can_collapse(category),
                unread: *unread,
                mentions: *mentions,
                ..CategoryEntry::default()
            },
            Line::Room { room, favorite } => CategoryEntry {
                room: crate::sidebar_row(room, *favorite, view),
                ..CategoryEntry::default()
            },
        });
    }
    let selected = view.selection.room.as_deref().and_then(|id| {
        view.rooms
            .iter()
            .find(|room| room.id == id && !room.direct && !view.denied_rooms.contains_key(id))
    });
    if !same_data
        || view.rooms != old.rooms
        || view.selection.room != old.selection.room
        || view.denied_rooms != old.denied_rooms
    {
        let source = selected.and_then(|room| {
            let mut placements = rows.iter().filter(|row| row.channel_ids.contains(&room.id));
            let source = placements.next()?;
            placements.next().is_none().then_some(source)
        });
        let can_order = rows.iter().all(|row| {
            matches!(
                row.kind.as_str(),
                "custom" | "channels" | "favorites" | "direct_messages"
            )
        });
        let choices = rows
            .iter()
            .enumerate()
            .map(|(index, row)| CategoryOption {
                id: row.id.as_str().into(),
                text: row.display_name.as_str().into(),
                kind: row.kind.as_str().into(),
                personal: row.kind == "custom",
                contains_room: selected.is_some_and(|room| row.channel_ids.contains(&room.id)),
                can_move: source.is_some_and(|source| group_move_allowed(source, row)),
                can_raise: can_order && index != 0,
                can_lower: can_order && index + 1 < rows.len(),
            })
            .collect::<Vec<_>>();
        panel.set_choices(ModelRc::new(VecModel::from(choices)));
        panel.set_room_id(selected.map_or("", |room| room.id.as_str()).into());
        panel.set_room_name(selected.map_or("", |room| room.name.as_str()).into());
    }
    let current = !pending && view.signed_in && state.team == view.selection.team;
    panel.set_ready(current && state.available && !state.loading && !state.saving);
    panel.set_loading(current && state.loading);
    panel.set_saving(current && state.saving);
    panel.set_error(if current { state.error.as_str() } else { "" }.into());
    panel.set_inline_error(
        if current && state.error_in_sidebar && !state.open {
            state.error.as_str()
        } else {
            ""
        }
        .into(),
    );
    panel.set_stamp(
        if current {
            state.revision.to_string()
        } else {
            String::new()
        }
        .into(),
    );
    panel.set_applied(state.applied.to_string().into());
    panel.set_open(current && state.open);
}

#[cfg(test)]
#[path = "sidebar_categories/tests.rs"]
mod tests;
