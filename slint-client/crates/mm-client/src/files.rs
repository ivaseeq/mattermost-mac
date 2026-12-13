use super::{Client, Error, Post, RawPost, Result, address, body, checked, validate_pending};
use reqwest::{Method, StatusCode, header};
use serde::{Deserialize, de::DeserializeOwned};
use std::collections::HashSet;
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tempfile::{NamedTempFile, TempPath};
use tokio::fs::{self, File};
use tokio::io::AsyncReadExt;
use tokio::runtime::Handle;
use tokio::sync::oneshot;
use tokio_util::io::ReaderStream;

pub const MAX_POST_FILES: usize = 5;
pub const MAX_PASTED_ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(10 * 60);

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct FileInfo {
    pub id: String,
    #[serde(default)]
    pub name: String,
    pub size: Option<u64>,
    pub mime_type: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct PostMetadata {
    files: Option<Vec<FileInfo>>,
}

pub(super) fn post_files(
    ids: Option<Vec<String>>,
    metadata: Option<PostMetadata>,
) -> Vec<FileInfo> {
    let embedded = metadata
        .and_then(|metadata| metadata.files)
        .unwrap_or_default();
    let ids = ids
        .filter(|ids| !ids.is_empty())
        .unwrap_or_else(|| embedded.iter().map(|file| file.id.clone()).collect());
    let mut seen = HashSet::new();
    ids.into_iter()
        .filter(|id| valid_file_id(id) && seen.insert(id.clone()))
        .take(MAX_POST_FILES)
        .map(|id| {
            embedded
                .iter()
                .find(|file| file.id == id)
                .cloned()
                .unwrap_or(FileInfo {
                    id,
                    name: String::new(),
                    size: None,
                    mime_type: None,
                })
        })
        .collect()
}

fn valid_file_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileError {
    Api(Error),
    Read,
    PasteTooLarge,
    Save,
    DestinationExists,
}

impl FileError {
    pub fn is_unauthorized(self) -> bool {
        matches!(self, Self::Api(error) if error.is_unauthorized())
    }
}

impl From<Error> for FileError {
    fn from(error: Error) -> Self {
        Self::Api(error)
    }
}

impl fmt::Display for FileError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Api(Error::Http(StatusCode::PAYLOAD_TOO_LARGE)) => {
                output.write_str("This file exceeds the server’s upload limit.")
            }
            Self::Api(error) => error.fmt(output),
            Self::Read => output.write_str("Couldn’t read the selected file."),
            Self::PasteTooLarge => {
                output.write_str("Pasted attachments must be at most 20 MiB each.")
            }
            Self::Save => {
                output.write_str("Couldn’t save the attachment to the selected location.")
            }
            Self::DestinationExists => output.write_str(
                "A file with that name already exists. Choose a different name or location.",
            ),
        }
    }
}

impl std::error::Error for FileError {}

/// A complete, closed attachment still owned by its temporary path.
/// Dropping it cancels the save.
#[must_use]
pub struct PreparedDownload {
    storage: DownloadStorage,
    destination: PathBuf,
    selected_parent: PathBuf,
}

impl PreparedDownload {
    /// Publish to the originally selected free name. Call from a disk worker
    /// or a background controller after checking the current access scope.
    pub fn publish(mut self) -> std::result::Result<(), FileError> {
        let current_parent =
            std::fs::canonicalize(&self.selected_parent).map_err(|_| FileError::Save)?;
        if self.destination.parent() != Some(&current_parent) {
            return Err(FileError::Save);
        }
        let DownloadDisk::Ready(temporary) = std::mem::take(&mut self.storage.disk) else {
            return Err(FileError::Save);
        };
        temporary
            .persist_noclobber(&self.destination)
            .map_err(|failure| {
                self.storage.disk = DownloadDisk::Ready(failure.path);
                if failure.error.kind() == std::io::ErrorKind::AlreadyExists {
                    FileError::DestinationExists
                } else {
                    FileError::Save
                }
            })
    }
}

#[derive(Default)]
enum DownloadDisk {
    #[default]
    Pending,
    Open(NamedTempFile),
    Ready(TempPath),
}

impl DownloadDisk {
    fn file(&mut self) -> std::result::Result<&mut NamedTempFile, FileError> {
        match self {
            Self::Open(file) => Ok(file),
            _ => Err(FileError::Save),
        }
    }

    fn discard(self) {
        match self {
            Self::Pending => {}
            Self::Open(file) => drop(file.into_temp_path()),
            Self::Ready(path) => drop(path),
        }
    }
}

struct DownloadStorage {
    disk: DownloadDisk,
    cleaned: Option<oneshot::Sender<()>>,
    runtime: Handle,
}

struct DiscardDownload(DownloadDisk, Option<oneshot::Sender<()>>);

impl Drop for DiscardDownload {
    fn drop(&mut self) {
        std::mem::take(&mut self.0).discard();
        drop(self.1.take());
    }
}

impl DownloadStorage {
    fn discard_on_worker(&mut self) {
        drop(DiscardDownload(
            std::mem::take(&mut self.disk),
            self.cleaned.take(),
        ));
    }
}

impl Drop for DownloadStorage {
    fn drop(&mut self) {
        let disk = std::mem::take(&mut self.disk);
        if matches!(disk, DownloadDisk::Pending) {
            return;
        }
        let discard = DiscardDownload(disk, self.cleaned.take());
        // Keep the close-before-unlink order even when runtime shutdown
        // discards the queued blocking task without running its closure.
        self.runtime.spawn_blocking(move || drop(discard));
    }
}

/// The blocking operation owns the staged file while it uses it. An aborted
/// transfer marks cancellation without waiting for a filesystem call to return.
struct DownloadTemp {
    storage: Option<DownloadStorage>,
    cancelled: Arc<AtomicBool>,
}

impl DownloadTemp {
    fn new(cleaned: Option<oneshot::Sender<()>>) -> Self {
        Self {
            storage: Some(DownloadStorage {
                disk: DownloadDisk::Pending,
                cleaned,
                runtime: Handle::current(),
            }),
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    async fn run(
        &mut self,
        work: impl FnOnce(&mut DownloadDisk) -> std::result::Result<(), FileError> + Send + 'static,
    ) -> std::result::Result<(), FileError> {
        let mut storage = self.storage.take().ok_or(FileError::Save)?;
        let cancelled = self.cancelled.clone();
        self.storage = Some(
            tokio::task::spawn_blocking(move || {
                if cancelled.load(Ordering::Acquire) {
                    storage.discard_on_worker();
                    return Err(FileError::Save);
                }
                let result = work(&mut storage.disk);
                if result.is_err() || cancelled.load(Ordering::Acquire) {
                    storage.discard_on_worker();
                    return Err(result.err().unwrap_or(FileError::Save));
                }
                Ok(storage)
            })
            .await
            .map_err(|_| FileError::Save)??,
        );
        Ok(())
    }

    fn finish(mut self) -> std::result::Result<DownloadStorage, FileError> {
        self.storage.take().ok_or(FileError::Save)
    }
}

impl Drop for DownloadTemp {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

impl Client {
    pub async fn file_info(&self, id: &str) -> Result<FileInfo> {
        if !valid_file_id(id) {
            return Err(Error::InvalidInput("Invalid attachment identifier."));
        }
        let info: FileInfo = self.get(&["files", id, "info"]).await?;
        if info.id != id {
            return Err(Error::InvalidResponse);
        }
        Ok(info)
    }

    /// Resolve local references to this account's unattached uploads. A file
    /// owner can still read metadata after losing channel membership.
    pub async fn verify_draft_files(
        &self,
        channel: &str,
        root: Option<&str>,
        ids: &[String],
    ) -> Result<Vec<Option<FileInfo>>> {
        if ids.is_empty() || ids.len() > MAX_POST_FILES || ids.iter().any(|id| !valid_file_id(id)) {
            return Err(Error::InvalidInput("Invalid draft attachment identifiers."));
        }
        self.require_draft_file_membership(channel).await?;

        #[derive(Deserialize)]
        struct UploadInfo {
            #[serde(flatten)]
            file: FileInfo,
            channel_id: String,
            user_id: String,
            delete_at: i64,
            #[serde(default)]
            post_id: String,
        }
        let mut files = Vec::with_capacity(ids.len());
        for id in ids {
            let info: Result<UploadInfo> = self.fresh_get(&["files", id, "info"]).await;
            files.push(match info {
                Ok(info)
                    if info.file.id == *id
                        && info.channel_id == channel
                        && info.user_id == self.me().id
                        && info.delete_at == 0
                        && info.post_id.is_empty() =>
                {
                    Some(info.file)
                }
                Err(Error::Http(StatusCode::FORBIDDEN | StatusCode::NOT_FOUND)) => None,
                Err(error) => return Err(error),
                _ => None,
            });
        }

        if let Some(root) = root {
            #[derive(Deserialize)]
            struct Root {
                id: String,
                channel_id: String,
                #[serde(default)]
                root_id: String,
                delete_at: i64,
            }
            let post: Root = self.fresh_get(&["posts", root]).await?;
            if post.id != root
                || post.channel_id != channel
                || post.delete_at != 0
                || !post.root_id.is_empty()
            {
                return Err(Error::InvalidResponse);
            }
        }
        self.require_draft_file_membership(channel).await?;
        Ok(files)
    }

    /// Revalidate the authenticated account's channel membership for draft file operations.
    pub async fn require_draft_file_membership(&self, channel: &str) -> Result<()> {
        self.require_membership(channel).await
    }

    pub async fn upload_file(
        &self,
        channel: &str,
        path: &Path,
    ) -> std::result::Result<FileInfo, FileError> {
        self.upload_file_with_limit(channel, path, None).await
    }

    pub async fn upload_pasted_file(
        &self,
        channel: &str,
        path: &Path,
    ) -> std::result::Result<FileInfo, FileError> {
        self.upload_file_with_limit(channel, path, Some(MAX_PASTED_ATTACHMENT_BYTES as u64))
            .await
    }

    async fn upload_file_with_limit(
        &self,
        channel: &str,
        path: &Path,
        limit: Option<u64>,
    ) -> std::result::Result<FileInfo, FileError> {
        address::endpoint(&self.server, &[channel])?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(FileError::Read)?;
        let read_error = |_: std::io::Error| FileError::Read;
        if !fs::metadata(path).await.map_err(read_error)?.is_file() {
            return Err(FileError::Read);
        }
        let file = File::open(path).await.map_err(read_error)?;
        let metadata = file.metadata().await.map_err(read_error)?;
        if !metadata.is_file() {
            return Err(FileError::Read);
        }
        let size = metadata.len();
        if limit.is_some_and(|limit| size > limit) {
            return Err(FileError::PasteTooLarge);
        }
        self.upload_body(
            channel,
            name,
            size,
            reqwest::Body::wrap_stream(ReaderStream::new(file.take(size))),
        )
        .await
    }

    pub async fn upload_pasted_image(
        &self,
        channel: &str,
        name: &str,
        bytes: Vec<u8>,
    ) -> std::result::Result<FileInfo, FileError> {
        address::endpoint(&self.server, &[channel])?;
        if bytes.len() > MAX_PASTED_ATTACHMENT_BYTES {
            return Err(FileError::PasteTooLarge);
        }
        if bytes.is_empty() {
            return Err(FileError::Read);
        }
        self.upload_body(channel, name, bytes.len() as u64, bytes.into())
            .await
    }

    async fn upload_body(
        &self,
        channel: &str,
        name: &str,
        size: u64,
        payload: reqwest::Body,
    ) -> std::result::Result<FileInfo, FileError> {
        #[derive(Deserialize)]
        struct Upload {
            file_infos: Vec<FileInfo>,
        }

        let upload: Upload = body(checked(
            self.request(Method::POST, &["files"])?
                .timeout(TRANSFER_TIMEOUT)
                .query(&[("channel_id", channel), ("filename", name)])
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .header(header::CONTENT_LENGTH, size)
                .body(payload)
                .send()
                .await,
        )?)
        .await?;
        let [mut info] =
            <[FileInfo; 1]>::try_from(upload.file_infos).map_err(|_| Error::InvalidResponse)?;
        if !valid_file_id(&info.id) {
            return Err(Error::InvalidResponse.into());
        }
        if info.name.is_empty() {
            info.name = name.to_owned();
        }
        Ok(info)
    }

    /// The authenticated server derivative, not an external URL or the original file.
    pub async fn image_thumbnail(&self, id: &str) -> Result<Vec<u8>> {
        const MAX_BYTES: usize = 2 * 1024 * 1024;
        if !valid_file_id(id) {
            return Err(Error::InvalidInput("Invalid attachment identifier."));
        }
        let mut response = checked(
            self.request(Method::GET, &["files", id, "thumbnail"])?
                .timeout(Duration::from_secs(10))
                .send()
                .await,
        )?;
        if response.status() != StatusCode::OK
            || response
                .content_length()
                .is_some_and(|n| n > MAX_BYTES as u64)
        {
            return Err(Error::InvalidResponse);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| Error::Transport)? {
            if chunk.len() > MAX_BYTES - bytes.len() {
                return Err(Error::InvalidResponse);
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    /// Recheck the exact posted attachment, then current membership. This
    /// proof is independent of cached timeline and thumbnail metadata.
    pub async fn require_post_attachment(&self, room: &str, post: &str, file: &str) -> Result<()> {
        if !valid_file_id(file) {
            return Err(Error::InvalidInput("Invalid attachment identifier."));
        }
        #[derive(Deserialize)]
        struct AttachmentPost {
            id: String,
            channel_id: String,
            delete_at: i64,
            file_ids: Option<Vec<String>>,
        }
        let response = checked(
            self.request(Method::GET, &["posts", post])?
                .header(header::CACHE_CONTROL, "no-cache, no-store")
                .timeout(Duration::from_secs(10))
                .send()
                .await,
        )?;
        let proof = bounded_preview_bytes(response, 512 * 1024).await?;
        let source: AttachmentPost =
            serde_json::from_slice(&proof).map_err(|_| Error::InvalidResponse)?;
        if source.id != post
            || source.channel_id != room
            || source.delete_at != 0
            || !source
                .file_ids
                .is_some_and(|ids| ids.iter().any(|id| id == file))
        {
            return Err(Error::Http(StatusCode::NOT_FOUND));
        }
        self.require_membership(room).await
    }

    /// Fetch the authenticated original for a bounded GIF preview.
    pub async fn post_gif_original(&self, room: &str, post: &str, file: &str) -> Result<Vec<u8>> {
        const MAX_BYTES: usize = 4 * 1024 * 1024;
        self.require_post_attachment(room, post, file).await?;
        let response = checked(
            self.request(Method::GET, &["files", file])?
                .header(header::CACHE_CONTROL, "no-cache, no-store")
                .timeout(Duration::from_secs(10))
                .send()
                .await,
        )?;
        bounded_preview_bytes(response, MAX_BYTES).await
    }

    /// Confirm the original published attachment before saving buffered bytes.
    pub async fn require_download_source(
        &self,
        room: &str,
        team: Option<&str>,
        post: &str,
        file: &str,
    ) -> Result<()> {
        #[derive(Deserialize)]
        struct FileOwner {
            id: String,
            post_id: String,
            channel_id: String,
            delete_at: i64,
        }
        #[derive(Deserialize)]
        struct PostLocation {
            channel_id: String,
            team_id: String,
            has_joined_channel: bool,
        }
        let gone = Error::Http(StatusCode::NOT_FOUND);
        let owner: FileOwner = self.download_metadata(&["files", file, "info"]).await?;
        if owner.id != file
            || owner.post_id != post
            || owner.channel_id != room
            || owner.delete_at != 0
        {
            return Err(gone);
        }
        // Mattermost can retire file rows asynchronously after deleting a
        // post. Check that the post itself still exists without fetching
        // its content or recording delivery through GET /posts/{post}.
        let location: PostLocation = self.download_metadata(&["posts", post, "info"]).await?;
        if location.channel_id != room
            || location.team_id != team.unwrap_or_default()
            || !location.has_joined_channel
        {
            return Err(gone);
        }
        Ok(())
    }

    async fn download_metadata<T: DeserializeOwned>(&self, path: &[&str]) -> Result<T> {
        let response = checked(
            self.request(Method::GET, path)?
                .header(header::CACHE_CONTROL, "no-cache, no-store")
                .timeout(Duration::from_secs(10))
                .send()
                .await,
        )?;
        let proof = bounded_preview_bytes(response, 128 * 1024).await?;
        serde_json::from_slice(&proof).map_err(|_| Error::InvalidResponse)
    }

    /// Stream into a sibling temporary file and publish only to a free path.
    /// A chooser result does not authorize replacing a file.
    pub async fn download_file(&self, id: &str, path: &Path) -> std::result::Result<(), FileError> {
        let (done, cleaned) = oneshot::channel();
        let result = async {
            let prepared = self.prepare_download_file_tracked(id, path, done).await?;
            tokio::task::spawn_blocking(move || prepared.publish())
                .await
                .map_err(|_| FileError::Save)?
        }
        .await;
        let _ = cleaned.await;
        result
    }

    /// Finish the transfer without publishing at the chosen destination.
    pub async fn prepare_download_file(
        &self,
        id: &str,
        path: &Path,
    ) -> std::result::Result<PreparedDownload, FileError> {
        let (done, cleaned) = oneshot::channel();
        let result = self.prepare_download_file_tracked(id, path, done).await;
        if result.is_err() {
            let _ = cleaned.await;
        }
        result
    }

    /// Prepare a save and close the notification after publication or after
    /// the disk owner has attempted cleanup, including on cancellation.
    pub async fn prepare_download_file_tracked(
        &self,
        id: &str,
        path: &Path,
        done: oneshot::Sender<()>,
    ) -> std::result::Result<PreparedDownload, FileError> {
        if !valid_file_id(id) {
            return Err(Error::InvalidInput("Invalid attachment identifier.").into());
        }
        let parent = path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .ok_or(FileError::Save)?;
        let save_error = |_: std::io::Error| FileError::Save;
        let selected_parent = std::path::absolute(parent).map_err(save_error)?;
        let parent = fs::canonicalize(&selected_parent)
            .await
            .map_err(save_error)?;
        let destination = parent.join(path.file_name().ok_or(FileError::Save)?);
        match fs::symlink_metadata(&destination).await {
            Ok(_) => return Err(FileError::DestinationExists),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(FileError::Save),
        }

        let mut response = checked(
            self.request(Method::GET, &["files", id])?
                .timeout(TRANSFER_TIMEOUT)
                .send()
                .await,
        )?;
        if response.status() != StatusCode::OK {
            return Err(Error::InvalidResponse.into());
        }
        let mut temporary = DownloadTemp::new(Some(done));
        temporary
            .run(move |state| {
                *state = DownloadDisk::Open(NamedTempFile::new_in(parent).map_err(save_error)?);
                Ok(())
            })
            .await?;
        while let Some(chunk) = response.chunk().await.map_err(|_| Error::Transport)? {
            temporary
                .run(move |state| state.file()?.write_all(&chunk).map_err(save_error))
                .await?;
        }
        temporary
            .run(move |state| {
                let file = state.file()?.as_file_mut();
                file.flush().map_err(save_error)?;
                file.sync_all().map_err(save_error)?;
                let DownloadDisk::Open(file) = std::mem::take(state) else {
                    return Err(FileError::Save);
                };
                *state = DownloadDisk::Ready(file.into_temp_path());
                Ok(())
            })
            .await?;

        Ok(PreparedDownload {
            storage: temporary.finish()?,
            destination,
            selected_parent,
        })
    }

    pub async fn send_with_files(
        &self,
        channel: &str,
        root: Option<&str>,
        body_text: &str,
        pending_id: &str,
        file_ids: &[String],
    ) -> Result<Post> {
        address::endpoint(&self.server, &[channel])?;
        if let Some(root) = root {
            address::endpoint(&self.server, &[root])?;
        }
        if body_text.trim().is_empty() && file_ids.is_empty() {
            return Err(Error::InvalidInput("Enter a message before sending."));
        }
        if file_ids.len() > MAX_POST_FILES {
            return Err(Error::InvalidInput(
                "Attach at most five files per message.",
            ));
        }
        let mut seen = HashSet::new();
        if file_ids
            .iter()
            .any(|id| !valid_file_id(id) || !seen.insert(id))
        {
            return Err(Error::InvalidInput("Invalid attachment identifier."));
        }
        validate_pending(pending_id)?;
        let mut payload = serde_json::json!({
            "channel_id": channel, "root_id": root.unwrap_or(""), "message": body_text,
            "pending_post_id": pending_id, "props": {"postroom_pending_id": pending_id}
        });
        if !file_ids.is_empty() {
            payload["file_ids"] = serde_json::json!(file_ids);
        }
        let raw: RawPost = body(checked(
            self.request(Method::POST, &["posts"])?
                .json(&payload)
                .send()
                .await,
        )?)
        .await?;
        self.post_from_raw(raw).await
    }
}

async fn bounded_preview_bytes(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    if response.status() != StatusCode::OK
        || response
            .content_length()
            .is_some_and(|n| n > max_bytes as u64)
    {
        return Err(Error::InvalidResponse);
    }
    let mut bytes = Vec::with_capacity(max_bytes);
    while let Some(chunk) = response.chunk().await.map_err(|_| Error::Transport)? {
        if chunk.len() > max_bytes - bytes.len() {
            return Err(Error::InvalidResponse);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_returns_while_a_started_write_still_owns_the_file() {
        use std::{future::Future, task::Poll};
        use tokio::sync::oneshot;

        struct HeldWrite<'a> {
            file: &'a mut NamedTempFile,
            entered: Option<oneshot::Sender<()>>,
            release: std::sync::mpsc::Receiver<()>,
        }

        impl Write for HeldWrite<'_> {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                let written = self.file.write(bytes)?;
                if let Some(entered) = self.entered.take() {
                    entered.send(()).unwrap();
                    self.release.recv().unwrap();
                }
                Ok(written)
            }

            fn flush(&mut self) -> std::io::Result<()> {
                self.file.flush()
            }
        }

        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let (directory, temp, release, cleaned) = runtime.block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let parent = directory.path().to_owned();
            let (done, cleaned) = oneshot::channel();
            let mut temp = DownloadTemp::new(Some(done));
            temp.run(move |state| {
                *state = DownloadDisk::Open(NamedTempFile::new_in(parent).unwrap());
                Ok(())
            })
            .await
            .unwrap();
            let (entered, writing) = oneshot::channel();
            let (release, held) = std::sync::mpsc::channel();
            {
                let mut write = std::pin::pin!(temp.run(move |state| {
                    HeldWrite {
                        file: state.file()?,
                        entered: Some(entered),
                        release: held,
                    }
                    .write_all(b"written before the disk stalled")
                    .map_err(|_| FileError::Save)
                }));
                std::future::poll_fn(|cx| {
                    assert!(write.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                writing.await.unwrap();
            }
            (directory, temp, release, cleaned)
        });
        let (finished, returned) = std::sync::mpsc::channel();
        let cancelling = std::thread::spawn(move || {
            drop(temp);
            let _ = finished.send(());
        });
        // The deadline only detects a blocked Drop. The write cannot leave
        // its barrier until this test releases it, even on the failure path.
        let cancelled_while_held = returned.recv_timeout(Duration::from_secs(2)).is_ok();
        let staged_while_held = std::fs::read_dir(directory.path()).unwrap().count();
        runtime.shutdown_timeout(Duration::ZERO);
        release.send(()).unwrap();
        cancelling.join().unwrap();
        assert!(
            cancelled_while_held,
            "cancellation waited for the held write"
        );
        assert_eq!(staged_while_held, 1);
        let _ = cleaned.blocking_recv();
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[test]
    fn cancelled_transfer_cannot_create_a_tempfile_from_the_blocking_queue() {
        use std::{future::Future, task::Poll};
        use tokio::sync::oneshot;

        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let (started, running) = oneshot::channel();
            let (release, held) = std::sync::mpsc::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                let _ = held.recv();
            });
            running.await.unwrap();

            let mut temp = DownloadTemp::new(None);
            let (entered, operation) = oneshot::channel();
            let parent = directory.path().to_owned();
            {
                let mut create = std::pin::pin!(temp.run(move |state| {
                    entered.send(()).unwrap();
                    *state = DownloadDisk::Open(NamedTempFile::new_in(parent).unwrap());
                    Ok(())
                }));
                std::future::poll_fn(|cx| {
                    assert!(create.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
            }
            drop(temp);
            release.send(()).unwrap();
            blocker.await.unwrap();
            assert!(operation.await.is_err(), "the cancelled disk operation ran");
            assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
        });
    }

    #[test]
    fn maps_attachments_in_post_order_and_keeps_missing_metadata_downloadable() {
        let metadata: PostMetadata = serde_json::from_value(serde_json::json!({
            "files": [
                {"id": "other", "name": "unrelated.txt"},
                {"id": "first", "name": "report.pdf", "mime_type": "application/pdf", "size": 5432}
            ]
        }))
        .unwrap();
        let files = post_files(
            Some(
                ["second", "first", "first", "../invalid"]
                    .map(str::to_owned)
                    .to_vec(),
            ),
            Some(metadata),
        );
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].id, "second");
        assert!(files[0].name.is_empty());
        assert_eq!(files[1].name, "report.pdf");
        assert_eq!(files[1].size, Some(5432));
        let metadata: PostMetadata = serde_json::from_str(r#"{"files":null}"#).unwrap();
        assert!(post_files(None, Some(metadata)).is_empty());
    }
}
