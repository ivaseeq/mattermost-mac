use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

const RECORD: &str = "window-state-v1.json";
const MAX_RECORD_BYTES: u64 = 1024;
const MAX_POINTS: f64 = 100_000.0;

/// A regular window's frame in AppKit screen points, including decorations.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowFrame {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl WindowFrame {
    pub fn is_valid(self) -> bool {
        self.x.abs() <= MAX_POINTS
            && self.y.abs() <= MAX_POINTS
            && (1.0..=MAX_POINTS).contains(&self.width)
            && (1.0..=MAX_POINTS).contains(&self.height)
    }
}

pub struct WindowStateStore {
    directory: PathBuf,
}

impl WindowStateStore {
    pub fn profile() -> Option<Self> {
        let dirs = ProjectDirs::from("io.github", "ivaseeq", "Postroom")?;
        Some(Self::at(dirs.data_local_dir()))
    }

    pub fn at(directory: &Path) -> Self {
        Self {
            directory: directory.to_owned(),
        }
    }

    pub fn load(&self) -> io::Result<Option<WindowFrame>> {
        let file = match File::open(self.directory.join(RECORD)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::new();
        file.take(MAX_RECORD_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_RECORD_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Window record is too large",
            ));
        }
        let frame: WindowFrame = serde_json::from_slice(&bytes)?;
        if !frame.is_valid() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid window geometry",
            ));
        }
        Ok(Some(frame))
    }

    pub fn save(&self, frame: WindowFrame) -> io::Result<()> {
        if !frame.is_valid() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid window geometry",
            ));
        }
        fs::create_dir_all(&self.directory)?;
        let mut pending = NamedTempFile::new_in(&self.directory)?;
        serde_json::to_writer(&mut pending, &frame)?;
        pending.as_file().sync_all()?;
        pending
            .persist(self.directory.join(RECORD))
            .map_err(|error| error.error)?;
        #[cfg(unix)]
        File::open(&self.directory)?.sync_all()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_round_trips_in_its_local_profile() {
        let profile = tempfile::tempdir().unwrap();
        let other_profile = tempfile::tempdir().unwrap();
        let frame = WindowFrame {
            x: -1400.0,
            y: 27.0,
            width: 980.0,
            height: 681.0,
        };
        WindowStateStore::at(profile.path()).save(frame).unwrap();
        assert_eq!(
            WindowStateStore::at(profile.path()).load().unwrap(),
            Some(frame)
        );
        assert_eq!(
            WindowStateStore::at(other_profile.path()).load().unwrap(),
            None
        );
        assert_eq!(
            fs::read_to_string(profile.path().join(RECORD)).unwrap(),
            r#"{"x":-1400.0,"y":27.0,"width":980.0,"height":681.0}"#,
        );
    }

    #[test]
    fn rejects_corrupt_oversized_and_degenerate_records() {
        let profile = tempfile::tempdir().unwrap();
        let store = WindowStateStore::at(profile.path());
        let path = profile.path().join(RECORD);
        for record in [
            b"{".to_vec(),
            br#"{"x":-4,"y":0,"width":0,"height":500}"#.to_vec(),
            br#"{"x":0,"y":0,"width":100001,"height":500}"#.to_vec(),
            vec![b' '; MAX_RECORD_BYTES as usize + 1],
        ] {
            fs::write(&path, record).unwrap();
            assert!(store.load().is_err());
        }
    }
}
