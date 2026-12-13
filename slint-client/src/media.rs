mod draft_preview;
mod gallery;
mod gif;
mod paste;
#[cfg(test)]
pub(crate) use gallery::{owning_post, wire_preview_with_dispatch};
pub(crate) use gallery::{sync_preview, wire_preview};
pub(crate) use paste::AttachmentSelection;
#[cfg(any(target_os = "macos", test))]
mod drop_files;
#[cfg(target_os = "macos")]
pub(crate) use drop_files::FileDrop;

use crate::FileRow;
#[cfg(test)]
use crate::MediaPreview;
#[cfg(any(target_os = "macos", test))]
use crate::{Postroom, Ui};
use mm_client::FileInfo;
use slint::{ComponentHandle, ModelRc, VecModel};
#[cfg(test)]
use std::rc::Rc;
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
                animated_gif: gif::is_gif(file),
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
        assert!(!preview.get_file().is_empty(), "Tab keeps the gallery open");
        press("\u{1b}");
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

        // An accessibility press can open a preview while keyboard focus is on
        // another control. Escape must still return to the attachment.
        name("Workspace menu").mock_single_click(PointerEventButton::Left);
        mock_elapsed_time(Duration::from_millis(48));
        press("\u{1b}");
        let preview_button =
            ElementHandle::find_by_accessible_label(&ui, "Preview image example.png")
                .find(|item| {
                    item.accessible_role() == Some(i_slint_backend_testing::AccessibleRole::Button)
                })
                .expect("preview action");
        preview_button.invoke_accessible_default_action();
        mock_elapsed_time(Duration::from_millis(48));
        assert_eq!(opens.get(), 3, "accessibility action opened the preview");
        assert_eq!(preview.get_file(), "testfile");
        press("\u{1b}");
        assert_eq!(preview.get_file(), "");
        press("\n");
        assert_eq!(
            opens.get(),
            4,
            "Escape must restore the AX-activated attachment"
        );
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 to identify rendered gallery controls"]
    fn compact_reply_preview_restores_focus_and_drops_the_removed_image() {
        use crate::controller::Snapshot;
        use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
        use slint::platform::{PointerEventButton, WindowEvent};
        use std::{cell::Cell, time::Duration};

        assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.window().set_size(slint::PhysicalSize::new(640, 760));
        ui.set_signed_in(true);
        ui.set_selected_room("fixture".into());
        ui.set_thread_root("root".into());
        let selected = FileInfo {
            id: "selected".into(),
            name: "a very long image name ".repeat(8) + ".png",
            size: None,
            mime_type: Some("image/png".into()),
        };
        let neighbour = FileInfo {
            id: "neighbour".into(),
            name: "neighbour.jpg".into(),
            size: None,
            mime_type: Some("image/jpeg".into()),
        };
        ui.set_reply_files(rows(&[selected.clone(), neighbour.clone()]));
        ui.show().unwrap();

        let opens = Rc::new(Cell::new(0));
        let opened = opens.clone();
        let weak = ui.as_weak();
        let preview = ui.global::<MediaPreview>();
        preview.on_open_draft(move |id, reply| {
            assert!(reply);
            assert_eq!(id, "selected");
            opened.set(opened.get() + 1);
            let ui = weak.unwrap();
            let preview = ui.global::<MediaPreview>();
            preview.set_draft_source("reply".into());
            preview.set_pixels(slint::Image::from_rgba8(slint::SharedPixelBuffer::new(
                3, 2,
            )));
            preview.set_state("ready".into());
            preview.set_file(id);
        });
        let weak = ui.as_weak();
        preview.on_close(move |restore| {
            let ui = weak.unwrap();
            let preview = ui.global::<MediaPreview>();
            preview.set_file("".into());
            preview.set_pixels(slint::Image::default());
            if restore {
                preview.set_return_focus("reply:selected".into());
            }
        });
        let button = |label: &str| {
            ElementHandle::find_by_accessible_label(&ui, label)
                .find(|item| item.accessible_role() == Some(AccessibleRole::Button))
                .unwrap_or_else(|| panic!("Missing {label}"))
        };
        let press = |key: &str| {
            ui.window()
                .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
            ui.window()
                .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
            mock_elapsed_time(Duration::from_millis(32));
        };
        mock_elapsed_time(Duration::from_millis(32));
        let remove = button(&format!("Remove attachment {}", selected.name));
        assert!(remove.absolute_position().x + remove.size().width <= 640.0);
        button(&format!("Preview image {}", selected.name))
            .mock_single_click(PointerEventButton::Left);
        assert_eq!(preview.get_pixels().size().width, 3);
        press("\u{1b}");
        press("\n");
        assert_eq!(opens.get(), 2);

        let mut view = Snapshot {
            reply_files: vec![neighbour.clone()],
            ..Snapshot::default()
        };
        view.selection.room(Some("fixture".into()));
        view.selection.thread(Some("root".into()));
        sync_preview(&ui, &view);
        ui.set_reply_files(rows(&[neighbour]));
        mock_elapsed_time(Duration::from_millis(32));
        assert_eq!(preview.get_pixels().size().width, 0);
        assert!(preview.get_file().is_empty());
        button("Remove attachment neighbour.jpg");
    }

    #[test]
    #[ignore = "requires SLINT_EMIT_DEBUG_INFO=1 to identify rendered gallery controls"]
    fn gallery_uses_arrow_keys_zoom_and_saves_the_selected_image_in_a_compact_window() {
        use crate::PostRow;
        use i_slint_backend_testing::{AccessibleRole, ElementHandle, mock_elapsed_time};
        use slint::platform::{PointerEventButton, WindowEvent};
        use std::{cell::RefCell, time::Duration};

        assert_eq!(option_env!("SLINT_EMIT_DEBUG_INFO"), Some("1"));
        i_slint_backend_testing::init_no_event_loop();
        let ui = Postroom::new().unwrap();
        ui.window().set_size(slint::PhysicalSize::new(640, 680));
        ui.show().unwrap();
        ui.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        ui.set_signed_in(true);
        ui.set_selected_room("fixture-room".into());
        let files = ["first", "second"].map(|name| FileInfo {
            id: name.into(),
            name: name.into(),
            mime_type: Some(
                if name == "first" {
                    "image/gif"
                } else {
                    "image/png"
                }
                .into(),
            ),
            size: Some(1),
        });
        ui.set_posts(ModelRc::new(VecModel::from(vec![PostRow {
            id: "post".into(),
            files: rows(&files),
            ..Default::default()
        }])));
        let preview = ui.global::<MediaPreview>();
        let make_ready = |preview: &MediaPreview<'_>, index, name: &str| {
            preview.set_count(2);
            preview.set_position(index);
            preview.set_file(name.into());
            preview.set_name(name.into());
            preview.set_pixels(slint::Image::from_rgba8(slint::SharedPixelBuffer::new(
                320, 240,
            )));
            preview.set_state("ready".into());
            preview.set_can_save(true);
            preview.set_animated(index == 1);
            preview.set_playing(false);
        };
        let weak = ui.as_weak();
        preview.on_open(move |_| make_ready(&weak.unwrap().global::<MediaPreview>(), 1, "first"));
        let weak = ui.as_weak();
        preview.on_step(move |step| {
            let ui = weak.unwrap();
            let preview = ui.global::<MediaPreview>();
            match (preview.get_position(), step) {
                (1, 1) => make_ready(&preview, 2, "second"),
                (2, -1) => make_ready(&preview, 1, "first"),
                _ => {}
            }
        });
        let weak = ui.as_weak();
        preview.on_selected_for_save(move || weak.unwrap().global::<MediaPreview>().get_file());
        let weak = ui.as_weak();
        preview.on_toggle_playback(move || {
            let ui = weak.unwrap();
            let preview = ui.global::<MediaPreview>();
            preview.set_playing(!preview.get_playing());
        });
        let weak = ui.as_weak();
        preview.on_close(move |_| weak.unwrap().global::<MediaPreview>().set_file("".into()));
        let saved = Rc::new(RefCell::new(Vec::new()));
        let observed = saved.clone();
        ui.on_download_file(move |id| observed.borrow_mut().push(id.to_string()));

        let settle = || mock_elapsed_time(Duration::from_millis(64));
        let click = |label| {
            ElementHandle::find_by_accessible_label(&ui, label)
                .find(|item| item.accessible_role() == Some(AccessibleRole::Button))
                .unwrap()
                .mock_single_click(PointerEventButton::Left);
            settle();
        };
        let press = |key: slint::platform::Key| {
            ui.window()
                .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
            ui.window()
                .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
            settle();
        };
        let image = |name| {
            ElementHandle::find_by_accessible_label(&ui, name)
                .find(|item| item.accessible_role() == Some(AccessibleRole::Image))
                .unwrap()
        };
        settle();
        click("Preview image first");
        assert!(!preview.get_playing());
        click("Play GIF");
        assert!(preview.get_playing());
        click("Pause GIF");
        assert!(!preview.get_playing());
        let fitted = image("first").size().width;
        click("Zoom in");
        assert!(image("first").size().width > fitted);

        press(slint::platform::Key::RightArrow);
        assert_eq!(preview.get_file(), "second");
        assert!(!preview.get_animated() && !preview.get_playing());
        assert!((image("second").size().width - fitted).abs() < 1.0);
        press(slint::platform::Key::RightArrow);
        click("Save selected image");
        assert_eq!(saved.borrow().as_slice(), ["second"]);
        press(slint::platform::Key::LeftArrow);
        assert_eq!(preview.get_file(), "first");
        press(slint::platform::Key::Escape);
        assert!(preview.get_file().is_empty());
    }
}
