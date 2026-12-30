use super::{gallery::Load, previewable, raster};
use mm_client::{Client, FileInfo};
use std::sync::Arc;
use tokio::sync::Semaphore;

pub(super) fn image<'a>(files: &'a [FileInfo], id: &str) -> Option<&'a FileInfo> {
    files.iter().find(|file| file.id == id && previewable(file))
}

pub(super) async fn load(
    client: Client,
    room: &str,
    root: Option<&str>,
    file: String,
    decoder: Arc<Semaphore>,
    current: impl Fn() -> bool,
) -> Load {
    let ids = [file];
    let verified = || async {
        let Ok(files) = client.verify_draft_files(room, root, &ids).await else {
            return false;
        };
        files
            .first()
            .and_then(Option::as_ref)
            .is_some_and(previewable)
    };
    if !current() || !verified().await || !current() {
        return Load::AccessLost;
    }
    let bytes = client.image_thumbnail(&ids[0]).await.ok();
    if !current() {
        return Load::AccessLost;
    }
    let pixels = if let Some(bytes) = bytes {
        let Ok(permit) = decoder.acquire_owned().await else {
            return Load::Missing;
        };
        if !current() {
            return Load::AccessLost;
        }
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            raster(&bytes)
        })
        .await
        .ok()
        .flatten()
    } else {
        None
    };
    if !current() || !verified().await || !current() {
        return Load::AccessLost;
    }
    Load::Available(pixels)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{DynamicImage, ImageFormat};
    use std::{
        io::Cursor,
        sync::atomic::{AtomicBool, Ordering},
        time::Duration,
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        time::timeout,
    };

    #[derive(Clone, Copy)]
    enum Change {
        None,
        Selection,
        Published,
        Membership,
        Owner,
    }

    async fn preview(format: ImageFormat, change: Change) -> Load {
        let mime = match format {
            ImageFormat::Png => "image/png",
            ImageFormat::Jpeg => "image/jpeg",
            _ => unreachable!(),
        };
        let mut encoded = Cursor::new(Vec::new());
        DynamicImage::new_rgb8(3, 2)
            .write_to(&mut encoded, format)
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = format!("http://{}/", listener.local_addr().unwrap());
        let current = Arc::new(AtomicBool::new(true));
        let visible = current.clone();
        let server = tokio::spawn(async move {
            const USER: &str = "/api/v4/users/me";
            const MEMBER: &str = "/api/v4/channels/room/members/viewer";
            const INFO: &str = "/api/v4/files/selected/info";
            const ROOT: &str = "/api/v4/posts/root";
            const THUMBNAIL: &str = "/api/v4/files/selected/thumbnail";
            let info = |owner: &str, post: &str| {
                format!(
                r#"{{"id":"selected","name":"fixture","mime_type":"{mime}","user_id":"{owner}","channel_id":"room","delete_at":0,"post_id":"{post}"}}"#
            ).into_bytes()
            };
            let mut requests = vec![
                (
                    USER,
                    200,
                    br#"{"id":"viewer","username":"fixture"}"#.to_vec(),
                ),
                (
                    MEMBER,
                    200,
                    br#"{"channel_id":"room","user_id":"viewer"}"#.to_vec(),
                ),
                (
                    INFO,
                    200,
                    info(
                        if matches!(change, Change::Owner) {
                            "other"
                        } else {
                            "viewer"
                        },
                        "",
                    ),
                ),
                (
                    ROOT,
                    200,
                    br#"{"id":"root","channel_id":"room","delete_at":0}"#.to_vec(),
                ),
                (
                    MEMBER,
                    200,
                    br#"{"channel_id":"room","user_id":"viewer"}"#.to_vec(),
                ),
            ];
            if !matches!(change, Change::Owner) {
                requests.push((THUMBNAIL, 200, encoded.into_inner()));
                if matches!(change, Change::Membership) {
                    requests.push((MEMBER, 403, b"{}".to_vec()));
                } else if !matches!(change, Change::Selection) {
                    requests.extend([
                        (
                            MEMBER,
                            200,
                            br#"{"channel_id":"room","user_id":"viewer"}"#.to_vec(),
                        ),
                        (
                            INFO,
                            200,
                            info(
                                "viewer",
                                if matches!(change, Change::Published) {
                                    "sent"
                                } else {
                                    ""
                                },
                            ),
                        ),
                        (
                            ROOT,
                            200,
                            br#"{"id":"root","channel_id":"room","delete_at":0}"#.to_vec(),
                        ),
                        (
                            MEMBER,
                            200,
                            br#"{"channel_id":"room","user_id":"viewer"}"#.to_vec(),
                        ),
                    ]);
                }
            }
            for (path, status, bytes) in requests {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut headers = Vec::new();
                while !headers.ends_with(b"\r\n\r\n") {
                    headers.push(stream.read_u8().await.unwrap());
                    assert!(headers.len() <= 8192);
                }
                let headers = String::from_utf8(headers).unwrap();
                assert_eq!(
                    headers.lines().next().unwrap(),
                    format!("GET {path} HTTP/1.1")
                );
                if matches!(path, MEMBER | INFO | ROOT) {
                    assert!(
                        headers
                            .to_ascii_lowercase()
                            .contains("cache-control: no-cache, no-store")
                    );
                }
                if path == THUMBNAIL && matches!(change, Change::Selection) {
                    visible.store(false, Ordering::Release);
                }
                let content = if path == THUMBNAIL {
                    mime
                } else {
                    "application/json"
                };
                let reason = if status == 200 { "OK" } else { "Forbidden" };
                stream.write_all(format!(
                    "HTTP/1.1 {status} {reason}\r\nConnection: close\r\nContent-Type: {content}\r\nContent-Length: {}\r\n\r\n",
                    bytes.len()
                ).as_bytes()).await.unwrap();
                stream.write_all(&bytes).await.unwrap();
            }
            assert!(
                timeout(Duration::from_millis(50), listener.accept())
                    .await
                    .is_err()
            );
        });
        timeout(Duration::from_secs(5), async {
            let client = Client::resume(&addr, "synthetic").await.unwrap();
            let pixels = load(
                client,
                "room",
                Some("root"),
                "selected".into(),
                Arc::new(Semaphore::new(1)),
                || current.load(Ordering::Acquire),
            )
            .await;
            server.await.unwrap();
            pixels
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn previews_only_the_selected_png_or_jpeg_after_verifying_the_reply_draft() {
        for format in [ImageFormat::Png, ImageFormat::Jpeg] {
            let Load::Available(Some((width, height, bytes))) = preview(format, Change::None).await
            else {
                panic!("a verified image should decode");
            };
            assert_eq!((width, height, bytes.len()), (3, 2, 24));
        }
    }

    #[tokio::test]
    async fn refuses_late_pixels_after_selection_publish_or_access_changes() {
        for change in [
            Change::Selection,
            Change::Published,
            Change::Membership,
            Change::Owner,
        ] {
            assert!(matches!(
                preview(ImageFormat::Png, change).await,
                Load::AccessLost
            ));
        }
    }
}
