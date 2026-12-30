//! Profile-wide interface preferences, independent of accounts and credentials.

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

const RECORD: &str = "appearance-v1.json";
const MAX_RECORD_BYTES: u64 = 4096;

#[derive(Debug, Copy, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Debug, Copy, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Density {
    #[default]
    Comfortable,
    Compact,
}

#[derive(Debug, Copy, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MessageSize {
    Small,
    #[default]
    Default,
    Large,
}

#[derive(Debug, Copy, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Language {
    #[default]
    System,
    English,
    Russian,
}

#[derive(Debug, Copy, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppearancePreferences {
    pub theme: Theme,
    pub density: Density,
    pub message_size: MessageSize,
    pub language: Language,
    // Missing fields in appearance-v1 use the platform preference.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub high_contrast: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reduce_motion: Option<bool>,
}

#[derive(Clone)]
pub struct AppearanceStore {
    directory: PathBuf,
}

impl AppearanceStore {
    pub fn profile() -> Option<Self> {
        let dirs = ProjectDirs::from("io.github", "ivaseeq", "Postroom")?;
        Some(Self::at(dirs.data_local_dir()))
    }

    pub fn at(directory: &Path) -> Self {
        Self {
            directory: directory.to_owned(),
        }
    }

    pub fn load(&self) -> io::Result<AppearancePreferences> {
        let file = match File::open(self.directory.join(RECORD)) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(AppearancePreferences::default());
            }
            Err(err) => return Err(err),
        };
        let mut bytes = Vec::new();
        file.take(MAX_RECORD_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_RECORD_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Appearance record is too large",
            ));
        }
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub fn save(&self, preferences: AppearancePreferences) -> io::Result<()> {
        fs::create_dir_all(&self.directory)?;
        let mut pending = NamedTempFile::new_in(&self.directory)?;
        serde_json::to_writer(&mut pending, &preferences)?;
        pending.as_file().sync_all()?;
        pending
            .persist(self.directory.join(RECORD))
            .map_err(|err| err.error)?;
        #[cfg(unix)]
        File::open(&self.directory)?.sync_all()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_preferences_survive_profile_reload() {
        let profile = tempfile::tempdir().unwrap();
        let other_profile = tempfile::tempdir().unwrap();
        let store = AppearanceStore::at(profile.path());
        assert_eq!(store.load().unwrap(), AppearancePreferences::default());
        let preferences = AppearancePreferences {
            theme: Theme::Dark,
            density: Density::Compact,
            message_size: MessageSize::Large,
            language: Language::Russian,
            high_contrast: Some(true),
            reduce_motion: Some(false),
        };
        store.save(preferences).unwrap();
        assert_eq!(
            AppearanceStore::at(profile.path()).load().unwrap(),
            preferences
        );
        assert_eq!(
            AppearanceStore::at(other_profile.path()).load().unwrap(),
            AppearancePreferences::default(),
        );
        store.save(AppearancePreferences::default()).unwrap();
        assert_eq!(
            AppearanceStore::at(profile.path()).load().unwrap(),
            AppearancePreferences::default()
        );
        assert_eq!(fs::read_dir(profile.path()).unwrap().count(), 1);
    }

    #[test]
    fn legacy_v1_keeps_choices_and_inherits_accessibility_defaults() {
        let profile = tempfile::tempdir().unwrap();
        fs::write(
            profile.path().join(RECORD),
            br#"{"theme":"dark","density":"compact","message_size":"large","language":"russian"}"#,
        )
        .unwrap();
        assert_eq!(
            AppearanceStore::at(profile.path()).load().unwrap(),
            AppearancePreferences {
                theme: Theme::Dark,
                density: Density::Compact,
                message_size: MessageSize::Large,
                language: Language::Russian,
                high_contrast: None,
                reduce_motion: None,
            }
        );
    }

    #[test]
    fn partial_records_default_and_oversized_records_are_rejected() {
        let profile = tempfile::tempdir().unwrap();
        let store = AppearanceStore::at(profile.path());
        let file = profile.path().join(RECORD);
        fs::write(&file, br#"{"theme":"light"}"#).unwrap();
        assert_eq!(
            store.load().unwrap(),
            AppearancePreferences {
                theme: Theme::Light,
                ..AppearancePreferences::default()
            }
        );
        fs::write(file, vec![b' '; MAX_RECORD_BYTES as usize + 1]).unwrap();
        assert_eq!(store.load().unwrap_err().kind(), io::ErrorKind::InvalidData);
    }
}
