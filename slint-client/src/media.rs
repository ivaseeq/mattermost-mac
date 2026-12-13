mod paste;
pub(crate) use paste::AttachmentSelection;

use crate::{FileRow, MediaPreview, Postroom, Ui, controller::ClientSlot};
use mm_client::FileInfo;
use slint::{ComponentHandle, ModelRc, VecModel};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
#[cfg(not(target_os = "linux"))]
use std::{fmt, path::PathBuf};

#[cfg(target_os = "macos")]
pub(crate) fn wire_paste(
    ui: &Postroom,
    state: &Ui,
    commands: &crate::Sender,
    navigation: &crate::Navigation,
) {
    wire_paste_with(ui, state, commands, navigation, paste::read_native);
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn wire_paste_with(
    ui: &Postroom,
    state: &Ui,
    commands: &crate::Sender,
    navigation: &crate::Navigation,
    read: impl Fn(Option<usize>) -> Result<Option<AttachmentSelection>, &'static str> + 'static,
) {
    use crate::{Command, ComposerTools, controller::AttachmentScope};
    use std::sync::atomic::Ordering;

    let (state, commands, navigation) = (state.clone(), commands.clone(), navigation.clone());
    let weak = ui.as_weak();
    let tools = ui.global::<ComposerTools>();
    tools.set_attachment_paste_enabled(true);
    tools.on_paste_attachments(move |reply| {
        let (scope, available) = {
            let state = state.lock().unwrap();
            let view = &state.view;
            let Some(scope) =
                AttachmentScope::capture(view, navigation.load(Ordering::Acquire), reply)
            else {
                return false;
            };
            let (files, uploading, delivery) = if reply {
                (
                    &view.reply_files,
                    view.reply_uploading,
                    &view.thread_delivery,
                )
            } else {
                (
                    &view.draft_files,
                    view.draft_uploading,
                    &view.channel_delivery,
                )
            };
            (
                scope,
                (!uploading && !delivery.busy)
                    .then(|| mm_client::MAX_POST_FILES.saturating_sub(files.len())),
            )
        };
        let result = read(available);
        if !scope.matches(
            &state.lock().unwrap().view,
            navigation.load(Ordering::Acquire),
        ) {
            return true;
        }
        match result {
            Ok(Some(selection)) => {
                let _ = commands.send(Command::PickAttachments(scope, selection));
                true
            }
            Ok(None) => false,
            Err(message) => {
                if let Some(ui) = weak.upgrade() {
                    ui.set_file_chooser_feedback(message.into());
                }
                true
            }
        }
    });
}

pub(crate) fn rows(files: &[FileInfo]) -> ModelRc<FileRow> {
    ModelRc::new(VecModel::from(
        files
            .iter()
            .map(|file| FileRow {
                id: file.id.as_str().into(),
                name: if file.name.is_empty() {
                    "Attachment"
                } else {
                    &file.name
                }
                .into(),
                detail: file.size.map(size_label).unwrap_or_default().into(),
                previewable: previewable(file),
            })
            .collect::<Vec<_>>(),
    ))
}

fn previewable(file: &FileInfo) -> bool {
    matches!(file.mime_type.as_deref(), Some("image/png" | "image/jpeg"))
}

fn raster(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut source = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    if !matches!(
        source.format(),
        Some(image::ImageFormat::Png | image::ImageFormat::Jpeg)
    ) {
        return None;
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(1024);
    limits.max_image_height = Some(1024);
    limits.max_alloc = Some(12 * 1024 * 1024);
    source.limits(limits);
    let rgba = source.decode().ok()?.into_rgba8();
    Some((rgba.width(), rgba.height(), rgba.into_raw()))
}

pub(crate) fn visible_file(view: &crate::controller::Snapshot, id: &str) -> Option<String> {
    view.posts
        .iter()
        .chain(view.replies.iter())
        .chain(&view.thread_parent)
        .flat_map(|post| &post.files)
        .find(|file| file.id == id && previewable(file))
        .map(|file| file.name.clone())
}

pub(crate) fn wire_preview(
    window: &Postroom,
    runtime: tokio::runtime::Handle,
    view: Ui,
    slot: ClientSlot,
) {
    let pending = Rc::new(RefCell::new(None::<tokio::task::JoinHandle<()>>));
    let revision = Rc::new(Cell::new(0_u64));
    let close_revision = revision.clone();
    let decoder = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
    let ui = window.as_weak();
    let close_pending = pending.clone();
    window.global::<MediaPreview>().on_close(move |restore| {
        close_revision.set(close_revision.get().wrapping_add(1));
        if let Some(task) = close_pending.borrow_mut().take() {
            task.abort();
        }
        if let Some(ui) = ui.upgrade() {
            let state = ui.global::<MediaPreview>();
            let file = state.get_file();
            state.set_file("".into());
            state.set_pixels(slint::Image::default());
            state.set_name("".into());
            state.set_state("".into());
            state.set_return_focus(if restore { file } else { "".into() });
        }
    });
    let ui = window.as_weak();
    window.global::<MediaPreview>().on_open(move |id| {
        let Some(window) = ui.upgrade() else { return };
        let Some((client, epoch)) = slot.lock().unwrap().clone() else {
            return;
        };
        let (name, selection, intent) = {
            let view = &view.lock().unwrap().view;
            if view.epoch != epoch {
                return;
            }
            let Some(name) = visible_file(view, id.as_str()) else {
                return;
            };
            (name, view.selection.clone(), view.intent)
        };
        let preview = window.global::<MediaPreview>();
        // Keep at most one active network request and no historical pixel cache.
        if !preview.get_file().is_empty() {
            return;
        }
        preview.set_return_focus("".into());
        preview.set_name(if name.is_empty() {
            "Image attachment".into()
        } else {
            name.into()
        });
        preview.set_state("loading".into());
        preview.set_file(id.clone());

        let file = id.to_string();
        let ticket = revision.get().wrapping_add(1);
        revision.set(ticket);
        let decoder = decoder.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let task = runtime.spawn(async move {
            let decoded = match client.image_thumbnail(&file).await {
                Ok(bytes) => {
                    let Ok(permit) = decoder.acquire_owned().await else {
                        return;
                    };
                    tokio::task::spawn_blocking(move || {
                        let _permit = permit;
                        raster(&bytes)
                    })
                    .await
                    .ok()
                    .flatten()
                }
                Err(_) => None,
            };
            let _ = tx.send(decoded);
        });
        pending.replace(Some(task));
        let (ui, view, revision) = (ui.clone(), view.clone(), revision.clone());
        let _ = slint::spawn_local(async move {
            let Ok(result) = rx.await else {
                return;
            };
            let Some(ui) = ui.upgrade() else {
                return;
            };
            let preview = ui.global::<MediaPreview>();
            if revision.get() != ticket || preview.get_file() != id {
                return;
            }
            {
                let view = &view.lock().unwrap().view;
                if view.epoch != epoch
                    || view.selection != selection
                    || view.intent != intent
                    || visible_file(view, id.as_str()).is_none()
                {
                    preview.invoke_close(false);
                    return;
                }
            }
            if let Some((w, h, bytes)) = result {
                let pixels =
                    slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&bytes, w, h);
                preview.set_pixels(slint::Image::from_rgba8(pixels));
                preview.set_state("ready".into());
            } else {
                preview.set_state("error".into());
            }
        });
    });
}

fn size_label(size: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    const GIB: u64 = MIB * 1024;
    if size >= GIB {
        format!("{:.1} GiB", size as f64 / GIB as f64)
    } else if size >= MIB {
        format!("{:.1} MiB", size as f64 / MIB as f64)
    } else if size >= KIB {
        format!("{:.1} KiB", size as f64 / KIB as f64)
    } else {
        format!("{size} B")
    }
}

#[cfg(not(target_os = "linux"))]
#[derive(Debug)]
pub(crate) struct DialogError;

#[cfg(not(target_os = "linux"))]
impl fmt::Display for DialogError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Couldn’t open the system file dialog.")
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::{DialogError, PathBuf};
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSModalResponseCancel, NSModalResponseOK, NSOpenPanel, NSSavePanel};
    use objc2_foundation::{NSString, NSURL};

    pub(crate) fn pick_files() -> Result<Option<Vec<PathBuf>>, DialogError> {
        let main = MainThreadMarker::new().ok_or(DialogError)?;
        let panel = NSOpenPanel::openPanel(main);
        panel.setCanChooseFiles(true);
        panel.setCanChooseDirectories(false);
        panel.setAllowsMultipleSelection(true);
        panel.setResolvesAliases(true);
        match panel.runModal() {
            response if response == NSModalResponseOK => {
                let urls = panel.URLs();
                if urls.count() == 0 {
                    return Err(DialogError);
                }
                (0..urls.count())
                    .map(|index| urls.objectAtIndex(index).to_file_path().ok_or(DialogError))
                    .collect::<Result<Vec<_>, _>>()
                    .map(Some)
            }
            response if response == NSModalResponseCancel => Ok(None),
            _ => Err(DialogError),
        }
    }

    pub(crate) fn save_file(suggested_name: &str) -> Result<Option<PathBuf>, DialogError> {
        let main = MainThreadMarker::new().ok_or(DialogError)?;
        let panel = NSSavePanel::savePanel(main);
        panel.setCanCreateDirectories(true);
        panel.setNameFieldStringValue(&NSString::from_str(&save_name(suggested_name)));
        match panel.runModal() {
            response if response == NSModalResponseOK => selected_path(panel.URL().as_deref()),
            response if response == NSModalResponseCancel => Ok(None),
            _ => Err(DialogError),
        }
    }

    fn selected_path(url: Option<&NSURL>) -> Result<Option<PathBuf>, DialogError> {
        url.and_then(NSURL::to_file_path)
            .map(Some)
            .ok_or(DialogError)
    }

    fn save_name(suggested: &str) -> String {
        let cleaned: String = suggested
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or_default()
            .chars()
            .filter(|character| !character.is_control() && *character != ':')
            .take(160)
            .collect();
        match cleaned.trim() {
            "" | "." | ".." => "attachment".to_owned(),
            name => name.to_owned(),
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod platform {
    use super::{DialogError, PathBuf};

    pub(crate) fn pick_files() -> Result<Option<Vec<PathBuf>>, DialogError> {
        Err(DialogError)
    }

    pub(crate) fn save_file(_suggested_name: &str) -> Result<Option<PathBuf>, DialogError> {
        Err(DialogError)
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) use platform::{pick_files, save_file};

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn encode(width: u32, height: u32, format: image::ImageFormat) -> Vec<u8> {
        let image = image::RgbImage::from_pixel(width, height, image::Rgb([64, 110, 165]));
        let mut bytes = Cursor::new(Vec::new());
        image.write_to(&mut bytes, format).unwrap();
        bytes.into_inner()
    }

    #[test]
    fn only_bounded_png_and_jpeg_pixels_are_decoded() {
        for format in [image::ImageFormat::Png, image::ImageFormat::Jpeg] {
            let (w, h, pixels) = raster(&encode(24, 12, format)).unwrap();
            assert_eq!((w, h, pixels.len()), (24, 12, 24 * 12 * 4));
            assert!(raster(&encode(1025, 1, format)).is_none());
        }
        assert!(raster(b"<svg></svg>").is_none());
        assert!(raster(b"\x89PNG\r\n\x1a\n").is_none());
    }

    #[test]
    fn neutral_feedback_expires_and_is_cleared_on_navigation() {
        use i_slint_backend_testing::{init_no_event_loop, mock_elapsed_time};
        use std::time::Duration;

        const NOTICE: &str = "The file chooser closed without selecting a file.";
        init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.show().unwrap();
        ui.set_signed_in(true);
        ui.set_selected_room("room-one".into());
        mock_elapsed_time(Duration::from_millis(32));
        ui.set_error_text("Unrelated failure".into());
        ui.set_file_chooser_feedback(NOTICE.into());
        mock_elapsed_time(Duration::from_millis(32));
        assert_eq!(ui.get_file_chooser_feedback(), NOTICE);
        assert_eq!(ui.get_error_text(), "Unrelated failure");
        mock_elapsed_time(Duration::from_secs(6));
        assert_eq!(ui.get_file_chooser_feedback(), "");

        ui.set_file_chooser_feedback(NOTICE.into());
        mock_elapsed_time(Duration::from_millis(32));
        ui.set_selected_room("room-two".into());
        mock_elapsed_time(Duration::from_millis(32));
        assert_eq!(ui.get_file_chooser_feedback(), "");
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 to identify rendered controls by accessible label"]
    fn delayed_preview_cannot_shift_visible_post_and_focus_returns_to_opener() {
        assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
        use crate::PostRow;
        use i_slint_backend_testing::{ElementHandle, mock_elapsed_time};
        use slint::platform::{PointerEventButton, WindowEvent};
        use std::{cell::Cell, time::Duration};

        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.window().set_size(slint::PhysicalSize::new(1180, 700));
        ui.show().unwrap();
        ui.set_signed_in(true);
        ui.set_selected_room("synthetic".into());
        ui.set_posts(ModelRc::new(VecModel::from(vec![PostRow {
            id: "post".into(),
            files: rows(&[FileInfo {
                id: "testfile".into(),
                name: "example.png".into(),
                mime_type: Some("image/png".into()),
                size: Some(120),
            }]),
            ..Default::default()
        }])));
        let opens = Rc::new(Cell::new(0));
        let count = opens.clone();
        let window = ui.as_weak();
        let preview = ui.global::<MediaPreview>();
        preview.on_open(move |id| {
            count.set(count.get() + 1);
            let ui = window.unwrap();
            let preview = ui.global::<MediaPreview>();
            preview.set_name("example.png".into());
            preview.set_state("loading".into());
            preview.set_file(id);
        });
        let window = ui.as_weak();
        preview.on_close(move |restore| {
            let ui = window.unwrap();
            let preview = ui.global::<MediaPreview>();
            let file = preview.get_file();
            preview.set_file("".into());
            if restore {
                preview.set_return_focus(file);
            }
        });
        let name = |label| {
            ElementHandle::find_by_accessible_label(&ui, label)
                .next()
                .unwrap_or_else(|| panic!("Missing {label}"))
        };
        let press = |key: &str| {
            ui.window()
                .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
            ui.window()
                .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
            mock_elapsed_time(Duration::from_millis(32));
        };
        mock_elapsed_time(Duration::from_millis(48));
        let before = name("Save attachment example.png").absolute_position();
        name("Preview image example.png").mock_single_click(PointerEventButton::Left);
        assert_eq!(preview.get_state(), "loading");
        assert_eq!(
            name("Save attachment example.png").absolute_position(),
            before
        );
        mock_elapsed_time(Duration::from_millis(450));
        let rgba = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(800, 200);
        preview.set_pixels(slint::Image::from_rgba8(rgba));
        preview.set_state("ready".into());
        mock_elapsed_time(Duration::from_millis(48));
        assert_eq!(
            name("Save attachment example.png").absolute_position(),
            before
        );
        press("\t");
        press("\n");
        assert_eq!(
            preview.get_file(),
            "",
            "Tab must not expose underlying workspace controls"
        );
        press("\n");
        assert_eq!(
            opens.get(),
            2,
            "leaving preview must restore the same opener's focus"
        );
        press("\u{1b}");
        assert_eq!(preview.get_file(), "");
    }
}
