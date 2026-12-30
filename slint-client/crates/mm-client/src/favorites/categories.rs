use crate::{Client, Error, RawChannel, Result, body, checked};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt,
    sync::{Arc, Weak},
};

#[cfg(test)]
mod tests;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SidebarCategory {
    pub id: String,
    pub user_id: String,
    pub team_id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub display_name: String,
    pub sorting: String,
    pub muted: bool,
    pub collapsed: bool,
    pub channel_ids: Vec<String>,
    #[serde(skip_serializing)]
    pub sort_order: Option<i64>,
    // Unknown fields may be meaningful on another server version. Keep them
    // for the snapshot comparison and refuse to replace a row carrying them.
    #[serde(flatten, skip_serializing)]
    extra: BTreeMap<String, Value>,
}

/// An ordered, validated snapshot from one authenticated client and team.
#[derive(Clone, Debug)]
pub struct SidebarCategories {
    session: Weak<crate::Me>,
    team_id: String,
    ordered: Vec<SidebarCategory>,
}

impl SidebarCategories {
    pub fn team_id(&self) -> &str {
        &self.team_id
    }

    pub fn categories(&self) -> &[SidebarCategory] {
        &self.ordered
    }
}

#[derive(Debug)]
pub enum SidebarCategoryChange {
    Create {
        name: String,
    },
    Rename {
        id: String,
        name: String,
    },
    Delete {
        id: String,
    },
    SetCollapsed {
        id: String,
        collapsed: bool,
    },
    Reorder {
        ids: Vec<String>,
    },
    MoveChannel {
        channel_id: String,
        destination_id: String,
    },
}

#[derive(Debug)]
pub struct SidebarCategoryUpdate {
    pub catalog: SidebarCategories,
    pub created_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SidebarCategoryError {
    Api(Error),
    Invalid(&'static str),
    Unsupported(&'static str),
    Conflict,
    /// The exact self-membership GET for the moved channel returned 404.
    MembershipMissing,
    /// The request may have taken effect. Refresh before offering a retry.
    Unconfirmed(Error),
}

impl From<Error> for SidebarCategoryError {
    fn from(error: Error) -> Self {
        Self::Api(error)
    }
}

impl fmt::Display for SidebarCategoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Api(error) => fmt::Display::fmt(error, f),
            Self::Invalid(message) | Self::Unsupported(message) => f.write_str(message),
            Self::Conflict => {
                f.write_str("The sidebar changed on the server. Refresh and try again.")
            }
            Self::MembershipMissing => f.write_str("You no longer belong to this channel."),
            Self::Unconfirmed(error) => write!(
                f,
                "Could not confirm the sidebar change. Refresh before retrying. {error}"
            ),
        }
    }
}

impl std::error::Error for SidebarCategoryError {}

type EditResult<T> = std::result::Result<T, SidebarCategoryError>;

#[derive(Deserialize)]
struct Catalog {
    categories: Vec<SidebarCategory>,
    order: Vec<String>,
}

fn unique_ids(ids: &[String]) -> bool {
    let mut seen = HashSet::with_capacity(ids.len());
    ids.iter().all(|id| !id.is_empty() && seen.insert(id))
}

impl Catalog {
    fn validate(self, user: &str, team: &str) -> Result<Vec<SidebarCategory>> {
        if self.order.is_empty()
            || self.order.len() != self.categories.len()
            || !unique_ids(&self.order)
        {
            return Err(Error::InvalidResponse);
        }

        let mut by_id = HashMap::with_capacity(self.categories.len());
        // Favorites is an independent preference. A channel can also retain
        // its personal placement while it is marked as a favorite.
        let mut placements = HashSet::new();
        let mut defaults = HashSet::new();
        for category in self.categories {
            if category.user_id != user
                || category.team_id != team
                || category.id == "order"
                || !category
                    .id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
                || if category.kind == "favorites" {
                    !unique_ids(&category.channel_ids)
                } else {
                    category
                        .channel_ids
                        .iter()
                        .any(|id| id.is_empty() || !placements.insert(id.clone()))
                }
                || (matches!(
                    category.kind.as_str(),
                    "favorites" | "channels" | "direct_messages"
                ) && !defaults.insert(category.kind.clone()))
                || by_id.insert(category.id.clone(), category).is_some()
            {
                return Err(Error::InvalidResponse);
            }
        }
        if defaults.len() != 3 {
            return Err(Error::InvalidResponse);
        }
        self.order
            .iter()
            .map(|id| by_id.remove(id).ok_or(Error::InvalidResponse))
            .collect()
    }
}

enum Write {
    Create(String),
    Delete(String),
    Single(SidebarCategory),
    Move(Vec<SidebarCategory>),
    Reorder(Vec<String>),
}

fn category_name(name: &str) -> EditResult<String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 64 || name.chars().any(char::is_control) {
        return Err(SidebarCategoryError::Invalid(
            "Enter a category name of 1 to 64 characters.",
        ));
    }
    Ok(name.into())
}

fn find<'a>(categories: &'a [SidebarCategory], id: &str) -> EditResult<&'a SidebarCategory> {
    categories
        .iter()
        .find(|row| row.id == id)
        .ok_or(SidebarCategoryError::Invalid(
            "This category is unavailable.",
        ))
}

fn replaceable(category: &SidebarCategory) -> bool {
    category.extra.is_empty()
        && matches!(
            category.sorting.as_str(),
            "" | "manual" | "recent" | "alpha"
        )
}

impl Write {
    fn plan(
        categories: &[SidebarCategory],
        change: SidebarCategoryChange,
    ) -> EditResult<Option<Self>> {
        let personal = |id: &str| {
            let row = find(categories, id)?;
            if row.kind == "custom" {
                Ok(row)
            } else {
                Err(SidebarCategoryError::Unsupported(
                    "Only personal categories can be renamed or deleted.",
                ))
            }
        };
        let write = match change {
            SidebarCategoryChange::Create { name } => Self::Create(category_name(&name)?),
            SidebarCategoryChange::Rename { id, name } => {
                let mut row = personal(&id)?.clone();
                let name = category_name(&name)?;
                if row.display_name == name {
                    return Ok(None);
                }
                row.display_name = name;
                Self::Single(row)
            }
            SidebarCategoryChange::Delete { id } => Self::Delete(personal(&id)?.id.clone()),
            SidebarCategoryChange::SetCollapsed { id, collapsed } => {
                let mut row = find(categories, &id)?.clone();
                if row.kind != "custom"
                    && !(matches!(
                        row.kind.as_str(),
                        "channels" | "favorites" | "direct_messages"
                    ) && row.channel_ids.is_empty())
                {
                    return Err(SidebarCategoryError::Unsupported(
                        "This category cannot be collapsed without rewriting other sidebar settings.",
                    ));
                }
                if row.collapsed == collapsed {
                    return Ok(None);
                }
                row.collapsed = collapsed;
                Self::Single(row)
            }
            SidebarCategoryChange::Reorder { ids } => {
                let requested: HashSet<_> = ids.iter().collect();
                if ids.len() != categories.len()
                    || requested.len() != ids.len()
                    || categories
                        .iter()
                        .any(|category| !requested.contains(&category.id))
                {
                    return Err(SidebarCategoryError::Invalid(
                        "Supply every category ID once.",
                    ));
                }
                if categories.iter().any(|category| {
                    !matches!(
                        category.kind.as_str(),
                        "channels" | "favorites" | "direct_messages" | "custom"
                    )
                }) {
                    return Err(SidebarCategoryError::Unsupported(
                        "This server manages part of the category order.",
                    ));
                }
                if ids
                    .iter()
                    .map(String::as_str)
                    .eq(categories.iter().map(|row| row.id.as_str()))
                {
                    return Ok(None);
                }
                Self::Reorder(ids)
            }
            SidebarCategoryChange::MoveChannel {
                channel_id,
                destination_id,
            } => {
                let mut source = categories
                    .iter()
                    .find(|row| row.channel_ids.contains(&channel_id))
                    .cloned()
                    .ok_or(SidebarCategoryError::Invalid(
                        "This channel is unavailable.",
                    ))?;
                let mut dest = find(categories, &destination_id)?.clone();
                if source.id == dest.id {
                    return Ok(None);
                }
                // Projected Channels also contains implicit placements. Resending
                // those other IDs would freeze their placements as explicit rows.
                if !(source.kind == "custom"
                    || source.kind == "channels" && source.channel_ids.len() == 1)
                    || !(dest.kind == "custom"
                        || dest.kind == "channels" && dest.channel_ids.is_empty())
                    || source.muted != dest.muted
                {
                    return Err(SidebarCategoryError::Unsupported(
                        "This move would also change Favorites, mute or other channel placements.",
                    ));
                }
                source.channel_ids.retain(|id| id != &channel_id);
                dest.channel_ids.push(channel_id);
                Self::Move(vec![source, dest])
            }
        };
        if write.replaced().iter().any(|row| !replaceable(row)) {
            return Err(SidebarCategoryError::Unsupported(
                "This server uses category settings this client cannot safely replace.",
            ));
        }
        // Never round-trip an overlapping channel through a non-Favorites
        // category PUT, even if preferences and categories disagree briefly.
        if !write.replaced().is_empty()
            && let Some(favorites) = categories.iter().find(|row| row.kind == "favorites")
        {
            let reserved: HashSet<_> = favorites.channel_ids.iter().collect();
            if write
                .replaced()
                .iter()
                .flat_map(|row| &row.channel_ids)
                .any(|id| reserved.contains(id))
            {
                return Err(SidebarCategoryError::Unsupported(
                    "This category update would replace a Favorites preference.",
                ));
            }
        }
        Ok(Some(write))
    }

    fn replaced(&self) -> &[SidebarCategory] {
        match self {
            Self::Single(row) => std::slice::from_ref(row),
            Self::Move(rows) => rows,
            _ => &[],
        }
    }

    fn confirmed(&self, catalog: &[SidebarCategory], added: Option<&str>) -> bool {
        match self {
            Self::Create(name) => added
                .and_then(|id| find(catalog, id).ok())
                .is_some_and(|row| {
                    row.kind == "custom"
                        && &row.display_name == name
                        && row.channel_ids.is_empty()
                        && !row.muted
                        && !row.collapsed
                        && row.sorting == "manual"
                }),
            Self::Delete(id) => catalog.iter().all(|row| &row.id != id),
            Self::Reorder(ids) => catalog.iter().map(|row| &row.id).eq(ids),
            _ => self.replaced().iter().all(|wanted| {
                find(catalog, &wanted.id).is_ok_and(|actual| {
                    actual.kind == wanted.kind
                        && actual.display_name == wanted.display_name
                        && actual.channel_ids == wanted.channel_ids
                        && actual.sorting == wanted.sorting
                        && actual.muted == wanted.muted
                        && actual.collapsed == wanted.collapsed
                })
            }),
        }
    }
}

fn path<'a>(me: &'a str, team: &'a str) -> [&'a str; 6] {
    ["users", me, "teams", team, "channels", "categories"]
}

impl Client {
    pub async fn sidebar_categories(&self, team: &str) -> Result<SidebarCategories> {
        if team.is_empty() || !team.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
            return Err(Error::InvalidInput("Select a valid team for this sidebar."));
        }
        let catalog: Catalog = self.fresh_get(&path(&self.me().id, team)).await?;
        Ok(SidebarCategories {
            session: Arc::downgrade(&self.me),
            team_id: team.into(),
            ordered: catalog.validate(&self.me().id, team)?,
        })
    }

    /// Compare against an unmodified server snapshot before writing. Stock
    /// Mattermost has no conditional category write. The last GET may read
    /// from a replica, and another client can write between GET and mutation.
    pub async fn change_sidebar_categories(
        &self,
        expected: &SidebarCategories,
        change: SidebarCategoryChange,
    ) -> EditResult<SidebarCategoryUpdate> {
        let me = self.me().id.as_str();
        let team = expected.team_id();
        if !expected.session.ptr_eq(&Arc::downgrade(&self.me)) {
            return Err(SidebarCategoryError::Invalid(
                "This sidebar belongs to another session.",
            ));
        }

        let moved = match &change {
            SidebarCategoryChange::MoveChannel { channel_id, .. } => Some(channel_id.clone()),
            _ => None,
        };
        let write = Write::plan(&expected.ordered, change)?;
        if let Some(write) = &write {
            self.verify_sidebar_channels(team, write.replaced(), moved.as_deref())
                .await?;
        }
        let fresh = self.sidebar_categories(team).await?;
        if fresh.ordered != expected.ordered {
            return Err(SidebarCategoryError::Conflict);
        }
        let Some(write) = write else {
            return Ok(SidebarCategoryUpdate {
                catalog: fresh,
                created_id: None,
            });
        };

        let mut endpoint = path(me, team).to_vec();
        let request = match &write {
            Write::Create(name) => self.request(Method::POST, &endpoint)?.json(&json!({
                "user_id": me, "team_id": team, "type": "custom", "display_name": name,
                "sorting": "manual", "channel_ids": [], "muted": false, "collapsed": false
            })),
            Write::Delete(id) => {
                endpoint.push(id);
                self.request(Method::DELETE, &endpoint)?
            }
            Write::Single(row) => {
                endpoint.push(&row.id);
                self.request(Method::PUT, &endpoint)?.json(row)
            }
            Write::Move(rows) => self.request(Method::PUT, &endpoint)?.json(rows),
            Write::Reorder(ids) => {
                endpoint.push("order");
                self.request(Method::PUT, &endpoint)?.json(ids)
            }
        };
        let response = checked(request.send().await);
        let created_id = match response {
            Ok(response) if matches!(&write, Write::Create(_)) => {
                let row: SidebarCategory = body(response)
                    .await
                    .map_err(SidebarCategoryError::Unconfirmed)?;
                if row.user_id != me
                    || row.team_id != team
                    || row.id.is_empty()
                    || fresh.ordered.iter().any(|existing| existing.id == row.id)
                {
                    return Err(SidebarCategoryError::Unconfirmed(Error::InvalidResponse));
                }
                Some(row.id)
            }
            // Without the ID returned by POST there is no unambiguous proof of
            // creation. Never retry this non-idempotent request automatically.
            Err(error) if error.may_have_sent() && matches!(&write, Write::Create(_)) => {
                return Err(SidebarCategoryError::Unconfirmed(error));
            }
            Err(error) if !error.may_have_sent() => return Err(error.into()),
            _ => None,
        };
        let catalog = self
            .sidebar_categories(team)
            .await
            .map_err(SidebarCategoryError::Unconfirmed)?;
        if !write.confirmed(&catalog.ordered, created_id.as_deref()) {
            return Err(SidebarCategoryError::Unconfirmed(Error::InvalidResponse));
        }
        Ok(SidebarCategoryUpdate {
            catalog,
            created_id,
        })
    }

    async fn verify_sidebar_channels(
        &self,
        team: &str,
        rows: &[SidebarCategory],
        moved: Option<&str>,
    ) -> EditResult<()> {
        if rows.iter().all(|row| row.channel_ids.is_empty()) {
            return Ok(());
        }
        // The stock handler silently drops IDs outside the joined directory.
        // Prove every submitted ID is a current O/P in this team before PUT.
        let joined: Vec<RawChannel> = self
            .fresh_get(&["users", &self.me().id, "teams", team, "channels"])
            .await?;
        let mut by_id = HashMap::with_capacity(joined.len());
        for room in joined {
            if room.id.is_empty() || by_id.insert(room.id.clone(), room).is_some() {
                return Err(Error::InvalidResponse.into());
            }
        }
        if rows.iter().flat_map(|row| &row.channel_ids).any(|id| {
            by_id.get(id).is_none_or(|room| {
                room.team_id != team
                    || room.delete_at != 0
                    || !matches!(room.kind.as_str(), "O" | "P")
            })
        }) {
            return Err(SidebarCategoryError::Unsupported(
                "The server cannot safely preserve all channels in this category.",
            ));
        }
        #[derive(Deserialize)]
        struct FavoritePreference {
            user_id: String,
            category: String,
            name: String,
        }
        let favorites: Option<Vec<FavoritePreference>> = self
            .fresh_get(&["users", &self.me().id, "preferences", "favorite_channel"])
            .await?;
        for favorite in favorites.into_iter().flatten() {
            if favorite.user_id != self.me().id || favorite.category != "favorite_channel" {
                return Err(Error::InvalidResponse.into());
            }
            // Updating a non-Favorites category deletes favorite preferences
            // for every submitted ID, including preferences that explicitly
            // store false and therefore have no visible Favorites placement.
            if rows
                .iter()
                .any(|row| row.channel_ids.contains(&favorite.name))
            {
                return Err(SidebarCategoryError::Unsupported(
                    "This category update would replace a Favorites preference.",
                ));
            }
        }
        if let Some(id) = moved {
            match self.require_membership(id).await {
                Err(error) if error.status() == Some(404) => {
                    return Err(SidebarCategoryError::MembershipMissing);
                }
                result => result?,
            }
        }
        Ok(())
    }
}
