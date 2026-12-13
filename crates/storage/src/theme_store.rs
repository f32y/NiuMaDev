use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::{fs, process};

use nmd_protocol::id::ThemeId;
use nmd_protocol::theme::{
    CustomThemeFile, is_reserved_theme_id, is_valid_theme_id, parse_theme_import_json,
};

use crate::error::StorageError;

pub const MAX_THEME_FILE_BYTES: usize = 256 * 1024;
static THEME_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThemeImportResult {
    pub theme: CustomThemeFile,
    pub themes: Vec<CustomThemeFile>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThemeDeleteResult {
    pub deleted: bool,
    pub themes: Vec<CustomThemeFile>,
}

fn read_bounded_theme_file(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;

    if !meta.is_file() || meta.len() > MAX_THEME_FILE_BYTES as u64 {
        return None;
    }

    let raw = fs::read_to_string(path).ok()?;

    (raw.len() <= MAX_THEME_FILE_BYTES).then_some(raw)
}

/// File-backed custom theme repository under `<dataDir>/themes/*.json`.
pub struct ThemeStore {
    themes_dir: PathBuf,
}

impl ThemeStore {
    pub fn open(themes_dir: impl AsRef<Path>) -> Self {
        Self {
            themes_dir: themes_dir.as_ref().to_path_buf(),
        }
    }

    pub fn themes_dir(&self) -> &Path {
        &self.themes_dir
    }

    pub fn list_custom_themes(&self) -> Vec<CustomThemeFile> {
        let Ok(entries) = fs::read_dir(&self.themes_dir) else {
            return Vec::new();
        };

        let mut by_id = BTreeMap::new();

        for entry in entries.flatten() {
            let file_name = entry.file_name();

            let Some(name) = file_name.to_str() else {
                continue;
            };

            let lower = name.to_ascii_lowercase();

            if !lower.ends_with(".json") || lower.ends_with(".tmp") {
                continue;
            }

            let Some(raw) = read_bounded_theme_file(&entry.path()) else {
                continue;
            };

            if let Ok(theme) = parse_theme_import_json(&raw, false) {
                by_id.insert(theme.id.clone(), theme);
            }
        }

        let mut themes: Vec<CustomThemeFile> = by_id.into_values().collect();

        themes.sort_by_key(|theme| theme.name.to_lowercase());

        themes
    }

    pub fn import_custom_theme(&self, raw_json: &str) -> Result<ThemeImportResult, StorageError> {
        if raw_json.len() > MAX_THEME_FILE_BYTES {
            return Err(StorageError::InvalidInput(
                "Theme JSON exceeds the 256 KB size limit.".to_string(),
            ));
        }

        let theme = parse_theme_import_json(raw_json, false).map_err(StorageError::InvalidInput)?;

        fs::create_dir_all(&self.themes_dir)?;

        let target_path = self.themes_dir.join(format!("{}.json", theme.id.as_str()));

        let seq = THEME_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);

        let temp_path = self.themes_dir.join(format!(
            "{}.json.tmp-{}-{seq}",
            theme.id.as_str(),
            process::id()
        ));

        let formatted = format!("{}\n", serde_json::to_string_pretty(&theme)?);

        if let Err(error) = fs::write(&temp_path, formatted) {
            let _ = fs::remove_file(&temp_path);

            return Err(StorageError::Io(error));
        }

        if let Err(error) = fs::rename(&temp_path, &target_path) {
            let _ = fs::remove_file(&temp_path);

            return Err(StorageError::Io(error));
        }

        let themes = self.list_custom_themes();

        Ok(ThemeImportResult { theme, themes })
    }

    pub fn delete_custom_theme(
        &self,
        theme_id: &ThemeId,
    ) -> Result<ThemeDeleteResult, StorageError> {
        if !is_valid_theme_id(theme_id.as_str()) || is_reserved_theme_id(theme_id.as_str()) {
            return Err(StorageError::InvalidInput(format!(
                "Cannot delete theme \"{}\".",
                theme_id.as_str()
            )));
        }

        let mut deleted = false;

        let canonical = self.themes_dir.join(format!("{}.json", theme_id.as_str()));

        if fs::remove_file(&canonical).is_ok() {
            deleted = true;
        } else if let Ok(entries) = fs::read_dir(&self.themes_dir) {
            for entry in entries.flatten() {
                let file_name = entry.file_name();

                let Some(name) = file_name.to_str() else {
                    continue;
                };

                if !name.to_ascii_lowercase().ends_with(".json") {
                    continue;
                }

                let Some(raw) = read_bounded_theme_file(&entry.path()) else {
                    continue;
                };

                if let Ok(parsed) = parse_theme_import_json(&raw, false)
                    && parsed.id == *theme_id
                    && fs::remove_file(entry.path()).is_ok()
                {
                    deleted = true;
                }
            }
        }

        let themes = self.list_custom_themes();

        Ok(ThemeDeleteResult { deleted, themes })
    }
}
