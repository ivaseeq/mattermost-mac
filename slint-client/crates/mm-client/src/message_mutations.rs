use reqwest::{Method, StatusCode};
use serde::Serialize;

use super::{Client, Error, Post, PostList, RawPost, Result, body, checked};

#[derive(Serialize)]
struct MessagePatch<'a> {
    message: &'a str,
}

impl Client {
    /// Patch only the text, preserving files, props, and other post fields.
    pub async fn edit_post(
        &self,
        room: &str,
        id: &str,
        original: &str,
        message: &str,
    ) -> Result<Post> {
        let current = self.post_for_mutation(room, id).await?;
        if current.message == message {
            return self.post_from_raw(current).await;
        }
        if current.message != original {
            return Err(Error::InvalidInput(
                "This message changed on the server. Reopen it to edit the latest version.",
            ));
        }
        if message.trim().is_empty() && current.file_ids.as_ref().is_none_or(Vec::is_empty) {
            return Err(Error::InvalidInput(
                "Enter a message or keep an attachment.",
            ));
        }
        let response = checked(
            self.request(Method::PUT, &["posts", id, "patch"])?
                .json(&MessagePatch { message })
                .send()
                .await,
        )?;
        let post: RawPost = body(response).await?;
        if post.id != id
            || post.channel_id != room
            || post.root_id != current.root_id
            || post.user_id != current.user_id
            || post.delete_at != 0
        {
            return Err(Error::InvalidResponse);
        }
        self.post_from_raw(post).await
    }

    /// Reauthorize a suspended editor without returning a cached message body.
    pub async fn verify_edit_target(&self, room: &str, id: &str) -> Result<()> {
        let post = self.post_for_mutation(room, id).await?;
        if post.user_id != self.me().id || post.kind.starts_with("system_") {
            return Err(Error::Http(StatusCode::FORBIDDEN));
        }
        Ok(())
    }

    pub async fn delete_post(&self, room: &str, id: &str) -> Result<()> {
        self.post_for_mutation(room, id).await?;
        checked(self.request(Method::DELETE, &["posts", id])?.send().await)?;
        Ok(())
    }

    pub async fn set_post_pinned(&self, room: &str, id: &str, pinned: bool) -> Result<()> {
        self.post_for_mutation(room, id).await?;
        let action = if pinned { "pin" } else { "unpin" };
        checked(
            self.request(Method::POST, &["posts", id, action])?
                .send()
                .await,
        )?;
        Ok(())
    }

    pub async fn pinned_posts(&self, room: &str) -> Result<Vec<Post>> {
        let mut list: PostList = self.get(&["channels", room, "pinned"]).await?;
        list.posts
            .retain(|id, post| id == &post.id && post.channel_id == room && post.is_pinned);
        let mut posts = self.posts_from_list(list, None).await?;
        // Readable public content can outlive channel membership.
        self.require_membership(room).await?;
        posts.reverse();
        Ok(posts)
    }

    async fn post_for_mutation(&self, room: &str, id: &str) -> Result<RawPost> {
        let post: RawPost = self.get(&["posts", id]).await?;
        if post.id != id || post.channel_id != room || post.delete_at != 0 {
            return Err(Error::Http(StatusCode::NOT_FOUND));
        }
        self.require_membership(room).await?;
        Ok(post)
    }
}
