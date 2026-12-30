use crate::{Client, Error, RawChannel, Result, checked};
use reqwest::Method;
use serde::Deserialize;
use serde_json::json;
use std::collections::HashSet;

mod categories;
pub use categories::{
    SidebarCategories, SidebarCategory, SidebarCategoryChange, SidebarCategoryError,
    SidebarCategoryUpdate,
};

#[derive(Deserialize)]
struct Categories {
    categories: Vec<Category>,
}

#[derive(Deserialize)]
struct Category {
    user_id: String,
    team_id: String,
    #[serde(rename = "type")]
    kind: String,
    channel_ids: Option<Vec<String>>,
}

impl Client {
    /// The order of IDs in the server's personal Favorites category.
    pub async fn favorite_channels(&self, team: &str) -> Result<Vec<String>> {
        let me = &self.me().id;
        let response: Categories = self
            .get(&["users", me, "teams", team, "channels", "categories"])
            .await?;
        let mut favorites = response.categories.into_iter().filter(|category| {
            category.kind == "favorites" && category.team_id == team && &category.user_id == me
        });
        let category = favorites.next().ok_or(Error::InvalidResponse)?;
        if favorites.next().is_some() {
            return Err(Error::InvalidResponse);
        }
        let mut seen = HashSet::new();
        let mut ids = category.channel_ids.unwrap_or_default();
        ids.retain(|id| !id.is_empty() && seen.insert(id.clone()));
        Ok(ids)
    }

    pub async fn set_channel_favorite(
        &self,
        team: &str,
        channel: &str,
        favorite: bool,
    ) -> Result<Vec<String>> {
        let candidate: RawChannel = self.get(&["channels", channel]).await?;
        if candidate.id != channel
            || candidate.team_id != team
            || candidate.delete_at != 0
            || !matches!(candidate.kind.as_str(), "O" | "P")
        {
            return Err(Error::InvalidInput(
                "This channel is no longer available in this team.",
            ));
        }

        // GET initializes categories on servers where this team has no sidebar yet.
        self.favorite_channels(team).await?;
        self.require_membership(channel).await?;

        // Mattermost updates the Favorites entry for this channel from the
        // preference. A category PUT would replace complete channel lists.
        let me = &self.me().id;
        let write = checked(
            self.request(Method::PUT, &["users", me, "preferences"])?
                .json(&[json!({
                    "user_id": me,
                    "category": "favorite_channel",
                    "name": channel,
                    "value": if favorite { "true" } else { "false" },
                })])
                .send()
                .await,
        );
        if let Err(error) = write
            && !error.may_have_sent()
        {
            return Err(error);
        }

        let confirmed = self.favorite_channels(team).await?;
        if confirmed.iter().any(|id| id == channel) != favorite {
            return Err(write.err().unwrap_or(Error::InvalidInput(
                "The server did not confirm the change to Favorites.",
            )));
        }
        Ok(confirmed)
    }
}
