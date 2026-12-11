use crate::FileRow;
use mm_client::FileInfo;
use slint::{ModelRc, VecModel};
use std::fmt;
use std::path::PathBuf;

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
            })
            .collect::<Vec<_>>(),
    ))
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

#[derive(Debug)]
pub(crate) struct DialogError;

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

    pub(crate) fn pick_file() -> Result<Option<PathBuf>, DialogError> {
        let main = MainThreadMarker::new().ok_or(DialogError)?;
        let panel = NSOpenPanel::openPanel(main);
        panel.setCanChooseFiles(true);
        panel.setCanChooseDirectories(false);
        panel.setAllowsMultipleSelection(false);
        panel.setResolvesAliases(true);
        match panel.runModal() {
            response if response == NSModalResponseOK => selected_path(panel.URL().as_deref()),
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

#[cfg(not(target_os = "macos"))]
mod platform {
    use super::{DialogError, PathBuf};

    pub(crate) fn pick_file() -> Result<Option<PathBuf>, DialogError> {
        Err(DialogError)
    }

    pub(crate) fn save_file(_suggested_name: &str) -> Result<Option<PathBuf>, DialogError> {
        Err(DialogError)
    }
}

pub(crate) use platform::{pick_file, save_file};
