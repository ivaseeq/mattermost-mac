use super::gallery::{Load, Pixels};
use image::{AnimationDecoder, ImageDecoder, codecs::gif::GifDecoder};
use mm_client::{Client, FileInfo};
use std::{
    io::Cursor,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_SIDE: u32 = 768;
const MAX_FRAMES: usize = 60;
const MAX_PIXELS: u64 = 6 * 1024 * 1024;
const MAX_DECODE: Duration = Duration::from_secs(2);
const MAX_PLAYBACK: Duration = Duration::from_secs(20);

pub(super) fn is_gif(file: &FileInfo) -> bool {
    file.mime_type.as_deref() == Some("image/gif")
}

struct Frame {
    pixels: Pixels,
    delay: Duration,
}

pub(super) struct Playback {
    frames: Vec<Frame>,
    index: usize,
    playing: bool,
}

impl Playback {
    pub(super) fn animated(&self) -> bool {
        self.frames.len() > 1
    }

    pub(super) fn playing(&self) -> bool {
        self.playing
    }

    pub(super) fn toggle(&mut self) {
        if !self.animated() {
            return;
        }
        self.playing = !self.playing;
        if self.playing && self.index + 1 == self.frames.len() {
            self.index = 0;
        }
    }

    pub(super) fn advance(&mut self) {
        if self.playing && self.index + 1 < self.frames.len() {
            self.index += 1;
        } else {
            self.playing = false;
        }
    }

    pub(super) fn pixels(&self) -> &Pixels {
        &self.frames[self.index].pixels
    }

    pub(super) fn delay(&self) -> Duration {
        self.frames[self.index].delay
    }
}

fn decode(bytes: &[u8], cancelled: &AtomicBool) -> Option<Playback> {
    let start = Instant::now();
    let stopped = || cancelled.load(Ordering::Acquire) || start.elapsed() >= MAX_DECODE;
    if bytes.len() > MAX_BYTES || stopped() {
        return None;
    }
    let mut decoder = GifDecoder::new(Cursor::new(bytes)).ok()?;
    let (width, height) = decoder.dimensions();
    if width == 0 || height == 0 {
        return None;
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    // Also bounds the temporary compositing buffers, independently of the
    // 24 MiB limit for all retained RGBA frames below.
    limits.max_alloc = Some(8 * 1024 * 1024);
    decoder.set_limits(limits).ok()?;
    let frame_pixels = u64::from(width) * u64::from(height);
    let mut source = decoder.into_frames();
    let mut frames = Vec::new();
    let mut duration = Duration::ZERO;
    loop {
        if stopped() {
            return None;
        }
        let Some(frame) = source.next() else { break };
        if stopped()
            || frames.len() >= MAX_FRAMES
            || frame_pixels * (frames.len() as u64 + 1) > MAX_PIXELS
        {
            return None;
        }
        let frame = frame.ok()?;
        let (ms, divisor) = frame.delay().numer_denom_ms();
        let delay = Duration::from_millis(u64::from(ms / divisor).clamp(40, 1_000));
        duration += delay;
        if duration > MAX_PLAYBACK {
            return None;
        }
        frames.push(Frame {
            pixels: (width, height, frame.into_buffer().into_raw()),
            delay,
        });
    }
    (!frames.is_empty()).then_some(Playback {
        frames,
        index: 0,
        playing: false,
    })
}

pub(super) async fn load(
    client: Client,
    room: &str,
    post: &str,
    file: &str,
    decoder: Arc<Semaphore>,
    cancelled: Arc<AtomicBool>,
) -> Load {
    if cancelled.load(Ordering::Acquire) {
        return Load::AccessLost;
    }
    let bytes = match client.post_gif_original(room, post, file).await {
        Ok(bytes) => bytes,
        Err(error) if matches!(error.status(), Some(401 | 403 | 404)) => return Load::AccessLost,
        Err(_) => return Load::Missing,
    };
    let Ok(permit) = decoder.acquire_owned().await else {
        return Load::Missing;
    };
    let decode_cancelled = cancelled.clone();
    let decoded = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        decode(&bytes, &decode_cancelled)
    })
    .await
    .ok()
    .flatten();
    if cancelled.load(Ordering::Acquire)
        || client
            .require_post_attachment(room, post, file)
            .await
            .is_err()
        || cancelled.load(Ordering::Acquire)
    {
        return Load::AccessLost;
    }
    decoded.map_or(Load::Missing, Load::Animation)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{
        Delay, Frame as ImageFrame, Rgba, RgbaImage,
        codecs::gif::{GifEncoder, Repeat},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        time::timeout,
    };

    fn sample(width: u32, height: u32, count: usize, delay: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut encoder = GifEncoder::new(&mut bytes);
            encoder.set_repeat(Repeat::Infinite).unwrap();
            for index in 0..count {
                encoder
                    .encode_frame(ImageFrame::from_parts(
                        RgbaImage::from_pixel(width, height, Rgba([index as u8, 0, 0, 255])),
                        0,
                        0,
                        Delay::from_numer_denom_ms(delay, 1),
                    ))
                    .unwrap();
            }
        }
        bytes
    }

    #[test]
    fn real_gif_opens_paused_and_only_plays_one_pass_per_action() {
        let bytes = sample(3, 2, 3, 10);
        let mut gif = decode(&bytes, &AtomicBool::new(false)).unwrap();
        assert!(gif.animated());
        assert!(!gif.playing());
        assert_eq!(gif.index, 0);
        assert_eq!(gif.delay(), Duration::from_millis(40));
        assert_eq!(
            (gif.pixels().0, gif.pixels().1, gif.pixels().2.len()),
            (3, 2, 24)
        );
        gif.advance();
        assert_eq!(gif.index, 0);
        gif.toggle();
        gif.advance();
        assert_eq!(gif.pixels().2[0], 1);
        gif.toggle();
        gif.advance();
        assert_eq!(gif.index, 1);
        gif.toggle();
        gif.advance();
        assert_eq!(gif.pixels().2[0], 2);
        gif.advance();
        assert!(!gif.playing());
        assert_eq!(gif.index, 2);
        gif.toggle();
        assert_eq!(gif.index, 0);
    }

    #[test]
    fn rejects_excess_bytes_dimensions_frames_duration_and_cancellation() {
        let active = AtomicBool::new(false);
        assert!(decode(&vec![0; MAX_BYTES + 1], &active).is_none());
        assert!(decode(&sample(MAX_SIDE + 1, 1, 1, 10), &active).is_none());
        assert!(decode(&sample(1, 1, MAX_FRAMES + 1, 10), &active).is_none());
        assert!(decode(&sample(1, 1, 21, 1_000), &active).is_none());
        assert!(decode(&sample(1, 1, 2, 10), &AtomicBool::new(true)).is_none());
    }

    #[test]
    fn rejects_aggregate_pixels_even_within_the_frame_count() {
        let count = (MAX_PIXELS / u64::from(MAX_SIDE).pow(2)) as usize + 1;
        assert!(
            decode(
                &sample(MAX_SIDE, MAX_SIDE, count, 10),
                &AtomicBool::new(false)
            )
            .is_none()
        );
    }

    #[derive(Clone, Copy)]
    enum Outcome {
        Allowed,
        Replaced,
        Revoked,
        Oversized,
        StreamOversized,
    }

    async fn http(outcome: Outcome) -> Load {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = format!("http://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            const POST: &str = "/api/v4/posts/post";
            const MEMBER: &str = "/api/v4/channels/room/members/viewer";
            const ORIGINAL: &str = "/api/v4/files/selected";
            let post = |file: &str| {
                format!(
                    r#"{{"id":"post","channel_id":"room","delete_at":0,"file_ids":["{file}"]}}"#
                )
                .into_bytes()
            };
            let member = br#"{"channel_id":"room","user_id":"viewer"}"#.to_vec();
            let mut responses = vec![
                (
                    "/api/v4/users/me",
                    200,
                    br#"{"id":"viewer","username":"fixture"}"#.to_vec(),
                ),
                (
                    POST,
                    200,
                    post(if matches!(outcome, Outcome::Replaced) {
                        "other"
                    } else {
                        "selected"
                    }),
                ),
            ];
            if !matches!(outcome, Outcome::Replaced) {
                responses.extend([
                    (MEMBER, 200, member.clone()),
                    (ORIGINAL, 200, sample(2, 2, 2, 50)),
                ]);
            }
            if matches!(outcome, Outcome::Allowed | Outcome::Revoked) {
                responses.push((POST, 200, post("selected")));
                responses.push(if matches!(outcome, Outcome::Revoked) {
                    (MEMBER, 403, b"{}".to_vec())
                } else {
                    (MEMBER, 200, member)
                });
            }
            for (path, code, body) in responses {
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
                if matches!(path, POST | MEMBER | ORIGINAL) {
                    assert!(
                        headers
                            .to_ascii_lowercase()
                            .contains("cache-control: no-cache, no-store")
                    );
                }
                if path == ORIGINAL && matches!(outcome, Outcome::StreamOversized) {
                    stream
                        .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
                        .await
                        .unwrap();
                    let _ = stream.write_all(&vec![0; MAX_BYTES + 1]).await;
                    continue;
                }
                let oversized = path == ORIGINAL && matches!(outcome, Outcome::Oversized);
                let length = if oversized { MAX_BYTES + 1 } else { body.len() };
                let reason = if code == 200 { "OK" } else { "Forbidden" };
                stream.write_all(format!(
                    "HTTP/1.1 {code} {reason}\r\nConnection: close\r\nContent-Length: {length}\r\n\r\n"
                ).as_bytes()).await.unwrap();
                if !oversized {
                    stream.write_all(&body).await.unwrap();
                }
            }
            assert!(
                timeout(Duration::from_millis(50), listener.accept())
                    .await
                    .is_err()
            );
        });
        timeout(Duration::from_secs(5), async {
            let client = Client::resume(&addr, "synthetic").await.unwrap();
            let result = load(
                client,
                "room",
                "post",
                "selected",
                Arc::new(Semaphore::new(1)),
                Arc::new(AtomicBool::new(false)),
            )
            .await;
            server.await.unwrap();
            result
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn only_the_exact_posted_file_is_fetched_and_revocation_discards_decoded_pixels() {
        assert!(matches!(http(Outcome::Allowed).await, Load::Animation(_)));
        assert!(matches!(http(Outcome::Replaced).await, Load::AccessLost));
        assert!(matches!(http(Outcome::Revoked).await, Load::AccessLost));
        assert!(matches!(http(Outcome::Oversized).await, Load::Missing));
        assert!(matches!(
            http(Outcome::StreamOversized).await,
            Load::Missing
        ));
    }
}
