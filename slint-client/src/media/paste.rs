use std::path::PathBuf;

pub(crate) enum AttachmentSelection {
    Files { paths: Vec<PathBuf>, pasted: bool },
    Image { name: &'static str, bytes: Vec<u8> },
}

impl From<Vec<PathBuf>> for AttachmentSelection {
    fn from(paths: Vec<PathBuf>) -> Self {
        Self::Files {
            paths,
            pasted: false,
        }
    }
}

#[cfg(any(target_os = "macos", test))]
mod read {
    use super::AttachmentSelection;
    use mm_client::{MAX_PASTED_ATTACHMENT_BYTES, MAX_POST_FILES};
    use std::{collections::HashSet, path::PathBuf};

    const FILE: &str = "public.file-url";
    const PNG: &str = "public.png";
    const JPEG: &str = "public.jpeg";
    const TIFF: &str = "public.tiff";
    const IMAGES: [(&str, &str); 3] = [
        (PNG, "Pasted image.png"),
        (JPEG, "Pasted image.jpg"),
        (TIFF, "Pasted image.tiff"),
    ];

    pub(super) trait Pasteboard {
        fn count(&self) -> usize;
        fn has(&self, index: usize, kind: &str) -> bool;
        fn file_url(&self, index: usize) -> Option<String>;
        fn image_data(&self, index: usize, kind: &str) -> Result<Vec<u8>, &'static str>;
    }

    pub(super) fn read_attachments(
        board: &impl Pasteboard,
        available: Option<usize>,
    ) -> Result<Option<AttachmentSelection>, &'static str> {
        let mut files = Vec::new();
        let mut image = None;
        let mut another_image = false;
        for index in 0..board.count() {
            if board.has(index, FILE) {
                if files.len() == MAX_POST_FILES {
                    return Err("A message can contain at most five attachments.");
                }
                files.push(index);
            } else if let Some(&(kind, name)) =
                IMAGES.iter().find(|(kind, _)| board.has(index, kind))
            {
                if image.is_none() {
                    image = Some((index, kind, name));
                } else {
                    another_image = true;
                }
            }
        }

        if !files.is_empty() {
            let available =
                available.ok_or("Wait for attachments or delivery to finish before pasting.")?;
            if available == 0 {
                return Err("Remove an attachment before pasting another.");
            }
            let mut seen = HashSet::new();
            let mut paths = Vec::new();
            for index in files {
                let path = board
                    .file_url(index)
                    .and_then(|url| local_file(&url))
                    .ok_or("Couldn’t read a local file from the clipboard.")?;
                seen.insert(path.clone());
                paths.push(path);
            }
            if seen.len() > available {
                return Err("The pasted files exceed this draft’s remaining attachment slots.");
            }
            return Ok(Some(AttachmentSelection::Files {
                paths,
                pasted: true,
            }));
        }

        let Some((index, kind, name)) = image else {
            return Ok(None);
        };
        let available =
            available.ok_or("Wait for attachments or delivery to finish before pasting.")?;
        if another_image {
            return Err("Paste one image at a time.");
        }
        if available == 0 {
            return Err("Remove an attachment before pasting another.");
        }
        let bytes = board.image_data(index, kind)?;
        if bytes.len() > MAX_PASTED_ATTACHMENT_BYTES {
            return Err("Pasted attachments must be at most 20 MiB each.");
        }
        let matches_type = match kind {
            PNG => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
            JPEG => bytes.starts_with(b"\xff\xd8\xff"),
            TIFF => bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*"),
            _ => false,
        };
        if !matches_type {
            return Err("Couldn’t read the clipboard image.");
        }
        Ok(Some(AttachmentSelection::Image { name, bytes }))
    }

    fn local_file(value: &str) -> Option<PathBuf> {
        let url = url::Url::parse(value).ok()?;
        if url.scheme() != "file"
            || url.host_str().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return None;
        }
        url.to_file_path().ok()
    }

    #[cfg(target_os = "macos")]
    pub(super) mod macos {
        use super::*;
        use objc2::rc::Retained;
        use objc2_app_kit::{NSPasteboard, NSPasteboardItem};
        use objc2_foundation::{NSArray, NSString};

        struct Items(Retained<NSArray<NSPasteboardItem>>);

        impl Pasteboard for Items {
            fn count(&self) -> usize {
                self.0.count()
            }

            fn has(&self, index: usize, kind: &str) -> bool {
                self.0
                    .objectAtIndex(index)
                    .types()
                    .containsObject(&NSString::from_str(kind))
            }

            fn file_url(&self, index: usize) -> Option<String> {
                Some(
                    self.0
                        .objectAtIndex(index)
                        .stringForType(&NSString::from_str(FILE))?
                        .to_string(),
                )
            }

            fn image_data(&self, index: usize, kind: &str) -> Result<Vec<u8>, &'static str> {
                let data = self
                    .0
                    .objectAtIndex(index)
                    .dataForType(&NSString::from_str(kind))
                    .ok_or("Couldn’t read the clipboard image.")?;
                if data.length() > MAX_PASTED_ATTACHMENT_BYTES {
                    return Err("Pasted attachments must be at most 20 MiB each.");
                }
                Ok(data.to_vec())
            }
        }

        pub(in crate::media) fn read(
            available: Option<usize>,
        ) -> Result<Option<AttachmentSelection>, &'static str> {
            // Called only from the focused editor's explicit Command+V handler.
            let pasteboard = NSPasteboard::generalPasteboard();
            let revision = pasteboard.changeCount();
            let result = match pasteboard.pasteboardItems() {
                Some(items) => read_attachments(&Items(items), available),
                None => Ok(None),
            };
            if pasteboard.changeCount() != revision {
                return Err("The clipboard changed. Paste again to use its current contents.");
            }
            result
        }
    }
}

#[cfg(target_os = "macos")]
pub(super) use read::macos::read as read_native;

#[cfg(test)]
mod tests {
    use super::{
        AttachmentSelection,
        read::{Pasteboard, read_attachments},
    };
    use std::{cell::RefCell, path::PathBuf};

    const FILE: &str = "public.file-url";
    const PNG: &str = "public.png";
    const TIFF: &str = "public.tiff";
    const TEXT: &str = "public.utf8-plain-text";

    #[derive(Default)]
    struct Fake<'a> {
        types: &'a [&'a [&'a str]],
        urls: &'a [&'a str],
        picture: &'a [u8],
        reads: RefCell<Vec<(usize, String)>>,
    }

    impl Pasteboard for Fake<'_> {
        fn count(&self) -> usize {
            self.types.len()
        }
        fn has(&self, index: usize, kind: &str) -> bool {
            self.types[index].contains(&kind)
        }
        fn file_url(&self, index: usize) -> Option<String> {
            self.reads.borrow_mut().push((index, FILE.into()));
            self.urls.get(index).map(|url| (*url).into())
        }
        fn image_data(&self, index: usize, kind: &str) -> Result<Vec<u8>, &'static str> {
            self.reads.borrow_mut().push((index, kind.into()));
            Ok(self.picture.to_vec())
        }
    }

    #[test]
    fn reads_only_the_highest_priority_representation() {
        let (base, first, second) = if cfg!(windows) {
            (
                r"C:\tmp",
                "file:///C:/tmp/R%C3%A9sum%C3%A9.txt",
                "file:///C:/tmp/two%20files.png",
            )
        } else {
            (
                "/tmp",
                "file:///tmp/R%C3%A9sum%C3%A9.txt",
                "file:///tmp/two%20files.png",
            )
        };
        let files = Fake {
            types: &[&[FILE, PNG, TEXT], &[PNG], &[FILE]],
            urls: &[first, "", second],
            ..Default::default()
        };
        let Some(AttachmentSelection::Files {
            paths,
            pasted: true,
        }) = read_attachments(&files, Some(2)).unwrap()
        else {
            panic!("expected copied files");
        };
        assert_eq!(
            paths,
            [
                PathBuf::from(base).join("Résumé.txt"),
                PathBuf::from(base).join("two files.png")
            ]
        );
        assert_eq!(
            files.reads.into_inner(),
            [(0, FILE.into()), (2, FILE.into())]
        );

        let image = Fake {
            types: &[&[TIFF, PNG, TEXT]],
            picture: b"\x89PNG\r\n\x1a\n",
            ..Default::default()
        };
        let Some(AttachmentSelection::Image { name, bytes }) =
            read_attachments(&image, Some(1)).unwrap()
        else {
            panic!("expected a PNG attachment");
        };
        assert_eq!(name, "Pasted image.png");
        assert_eq!(bytes, image.picture);
        assert_eq!(image.reads.into_inner(), [(0, PNG.into())]);
    }

    #[test]
    fn leaves_text_unread_and_enforces_clipboard_attachment_limits() {
        let text = Fake {
            types: &[&[TEXT]],
            ..Default::default()
        };
        assert!(read_attachments(&text, None).unwrap().is_none());
        assert!(text.reads.borrow().is_empty());
        let image = Fake {
            types: &[&[PNG]],
            picture: b"\x89PNG\r\n\x1a\n",
            ..Default::default()
        };
        for unavailable in [None, Some(0)] {
            assert!(read_attachments(&image, unavailable).is_err());
        }
        assert!(image.reads.borrow().is_empty());

        let files = Fake {
            types: &[&[FILE], &[FILE]],
            urls: if cfg!(windows) {
                &["file:///C:/tmp/a", "file:///C:/tmp/b"]
            } else {
                &["file:///tmp/a", "file:///tmp/b"]
            },
            ..Default::default()
        };
        assert_eq!(
            read_attachments(&files, Some(1)).err(),
            Some("The pasted files exceed this draft’s remaining attachment slots.")
        );
        let foreign = Fake {
            types: &[&[FILE]],
            urls: &["file://elsewhere/tmp/a"],
            ..Default::default()
        };
        assert!(read_attachments(&foreign, Some(1)).is_err());
    }

    #[test]
    fn rejects_oversized_images_and_separate_image_items() {
        let bytes = vec![0; mm_client::MAX_PASTED_ATTACHMENT_BYTES + 1];
        let large = Fake {
            types: &[&[PNG]],
            picture: &bytes,
            ..Default::default()
        };
        assert_eq!(
            read_attachments(&large, Some(1)).err(),
            Some("Pasted attachments must be at most 20 MiB each.")
        );
        let multiple = Fake {
            types: &[&[PNG], &[TIFF]],
            ..Default::default()
        };
        assert!(read_attachments(&multiple, Some(2)).is_err());
        assert!(multiple.reads.borrow().is_empty());
    }
}
