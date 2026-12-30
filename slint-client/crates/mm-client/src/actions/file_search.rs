use futures_util::{StreamExt, stream};
use reqwest::{Method, StatusCode, header};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};

use super::{Client, Error, PAGE_SIZE, RawChannel, RawPost, Result, body, checked};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileSearchTarget {
    pub file_id: String,
    pub post_id: String,
    pub channel_id: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileSearchHit {
    pub target: FileSearchTarget,
    pub name: String,
    pub created_at: i64,
    pub thread_reply: bool,
}

#[derive(Debug)]
pub struct FileSearchPage {
    pub hits: Vec<FileSearchHit>,
    pub order: Vec<String>,
    pub can_probe_next: bool,
    pub allowed_rooms: HashSet<String>,
}

#[derive(Deserialize)]
struct Candidate {
    id: String,
    #[serde(default)]
    post_id: String,
    channel_id: String,
}

#[derive(Deserialize)]
struct FileList {
    order: Vec<String>,
    file_infos: HashMap<String, Candidate>,
}

#[derive(Deserialize)]
struct FileMetadata {
    id: String,
    post_id: String,
    channel_id: String,
    delete_at: i64,
    name: String,
    create_at: i64,
}

fn filename_query(text: &str) -> Result<String> {
    if text.chars().count() > 256 || text.chars().any(char::is_control) {
        return Err(Error::InvalidInput("Enter a file name to search."));
    }
    // Send filename words as search candidates, never as manual search
    // operators. The verified name is matched literally before publication.
    let terms = text
        .split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(|word| format!("{word}*"))
        .collect::<Vec<_>>()
        .join(" ");
    if terms.is_empty() {
        return Err(Error::InvalidInput("Enter a file name to search."));
    }
    Ok(terms)
}

impl FileSearchTarget {
    fn valid(&self) -> bool {
        [&self.file_id, &self.post_id, &self.channel_id]
            .into_iter()
            .all(|id| {
                !id.is_empty()
                    && id.len() <= 64
                    && id.bytes().all(|byte| byte.is_ascii_alphanumeric())
            })
    }

    fn belongs_to(&self, post: &RawPost) -> bool {
        post.id == self.post_id
            && post.channel_id == self.channel_id
            && post.delete_at == 0
            && post
                .file_ids
                .as_ref()
                .is_some_and(|ids| ids.contains(&self.file_id))
    }
}

impl Client {
    pub async fn search_file_names(
        &self,
        team: &str,
        text: &str,
        page: u32,
        retained_rooms: &HashSet<String>,
    ) -> Result<FileSearchPage> {
        let terms = filename_query(text)?;
        let list: FileList = body(checked(
            self.request(Method::POST, &["teams", team, "files", "search"])?
                .json(&serde_json::json!({
                    "terms": terms, "page": page, "per_page": PAGE_SIZE,
                    "is_or_search": false, "include_deleted_channels": false,
                }))
                .send()
                .await,
        )?)
        .await?;
        // Stock SQL can return up to 100 rows regardless of per_page.
        if list.order.len() > 100 {
            return Err(Error::InvalidResponse);
        }
        let mut targets = Vec::new();
        let mut seen = HashSet::new();
        for id in &list.order {
            let Some(candidate) = list.file_infos.get(id).filter(|file| file.id == *id) else {
                return Err(Error::InvalidResponse);
            };
            let target = FileSearchTarget {
                file_id: id.clone(),
                post_id: candidate.post_id.clone(),
                channel_id: candidate.channel_id.clone(),
            };
            if target.valid() && seen.insert(id) {
                targets.push(target);
            }
        }
        let (hits, allowed_rooms) = self
            .verify_file_names(team, text, &targets, retained_rooms)
            .await?;
        Ok(FileSearchPage {
            hits,
            can_probe_next: !list.order.is_empty() && list.order.len() <= PAGE_SIZE,
            order: list.order,
            allowed_rooms,
        })
    }

    /// Read metadata and exact post records again. Nothing from the search
    /// index or the previous result model is used as a displayed filename.
    pub async fn refresh_file_names(
        &self,
        team: &str,
        text: &str,
        targets: &[FileSearchTarget],
    ) -> Result<Vec<FileSearchHit>> {
        Ok(self
            .verify_file_names(team, text, targets, &HashSet::new())
            .await?
            .0)
    }

    async fn verify_file_names(
        &self,
        team: &str,
        text: &str,
        targets: &[FileSearchTarget],
        retained_rooms: &HashSet<String>,
    ) -> Result<(Vec<FileSearchHit>, HashSet<String>)> {
        let needle = text.trim().to_lowercase();
        let mut verified = Vec::new();
        for batch in targets.chunks(100) {
            let post_ids: HashSet<_> = batch
                .iter()
                .filter(|target| target.valid())
                .map(|target| target.post_id.as_str())
                .collect();
            if post_ids.is_empty() {
                continue;
            }
            let mut ids: Vec<_> = post_ids.into_iter().collect();
            ids.sort_unstable();
            let response = checked(
                self.request(Method::POST, &["posts", "ids"])?
                    .header(header::CACHE_CONTROL, "no-cache, no-store")
                    .json(&ids)
                    .send()
                    .await,
            );
            let posts: Vec<RawPost> = match response {
                Err(error) if missing(error) => continue,
                response => body(response?).await?,
            };
            let mut by_id = HashMap::new();
            for post in posts {
                if ids.binary_search(&post.id.as_str()).is_err()
                    || by_id.insert(post.id.clone(), post).is_some()
                {
                    return Err(Error::InvalidResponse);
                }
            }
            let outcomes = stream::iter(batch.iter().cloned().filter_map(|target| {
                let post = by_id
                    .get(&target.post_id)
                    .filter(|post| target.valid() && target.belongs_to(post))?;
                let thread_reply = !post.root_id.is_empty();
                let needle = &needle;
                Some(async move {
                    let info: FileMetadata =
                        match self.fresh_get(&["files", &target.file_id, "info"]).await {
                            Ok(info) => info,
                            Err(error) if missing(error) => return Ok(None),
                            Err(error) => return Err(error),
                        };
                    Ok((info.id == target.file_id
                        && info.post_id == target.post_id
                        && info.channel_id == target.channel_id
                        && info.delete_at == 0
                        && !info.name.is_empty()
                        && !info.name.chars().any(char::is_control)
                        && info.name.to_lowercase().contains(needle.as_str()))
                    .then(|| FileSearchHit {
                        target,
                        name: info.name,
                        created_at: info.create_at,
                        thread_reply,
                    }))
                })
            }))
            .buffered(8)
            .collect::<Vec<_>>()
            .await;
            for hit in outcomes {
                verified.extend(hit?);
            }
        }
        // The directory bounds the team and archived channels. Check
        // each retained or incoming room's exact membership after that read.
        let directory: Vec<RawChannel> = self.fresh_get(&["users", "me", "channels"]).await?;
        let joined: HashSet<_> = directory
            .into_iter()
            .filter(|room| room.delete_at == 0 && (room.team_id == team || room.direct()))
            .map(|room| room.id)
            .collect();
        let rooms: HashSet<_> = targets
            .iter()
            .filter(|target| target.valid())
            .map(|target| &target.channel_id)
            .chain(retained_rooms)
            .filter(|room| joined.contains(*room))
            .cloned()
            .collect();
        let responses = stream::iter(rooms.into_iter().map(|room| async move {
            let access = self.require_membership(&room).await;
            (room, access)
        }))
        .buffer_unordered(8)
        .collect::<Vec<_>>()
        .await;
        let mut allowed = HashSet::new();
        for (room, access) in responses {
            match access {
                Ok(()) => {
                    allowed.insert(room);
                }
                Err(error) if missing(error) => {}
                Err(error) => return Err(error),
            }
        }
        verified.retain(|hit| allowed.contains(&hit.target.channel_id));
        Ok((verified, allowed))
    }
}

fn missing(error: Error) -> bool {
    matches!(
        error,
        Error::Http(StatusCode::FORBIDDEN | StatusCode::NOT_FOUND)
    )
}

#[cfg(test)]
mod tests;
