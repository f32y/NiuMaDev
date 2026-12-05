use std::collections::BTreeMap;

use nmt_protocol::id::ChatId;
use nmt_protocol::state::{
    AppPreferences, AppPreferencesPatch, DesktopUiState, DesktopUiStatePatch, PatchedAppState,
    PersistedAppState, create_default_desktop_ui_state, create_default_preferences,
    normalize_status_bar_items,
};
use rusqlite::{OptionalExtension, params};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::{SqliteDatabase, u64_to_i64};
use crate::error::StorageError;

const PREFERENCES_STATE_KEY: &str = "preferences";
const DESKTOP_UI_STATE_KEY: &str = "desktop_ui";

impl SqliteDatabase {
    pub fn get_all_drafts(&self) -> Result<BTreeMap<ChatId, String>, StorageError> {
        let mut statement = self
            .conn
            .prepare_cached("SELECT session_id, text FROM session_drafts")?;

        let mut rows = statement.query([])?;
        let mut drafts = BTreeMap::new();

        while let Some(row) = rows.next()? {
            let chat_id: String = row.get(0)?;
            let text: String = row.get(1)?;

            if !text.is_empty() {
                drafts.insert(ChatId::from(chat_id), text);
            }
        }

        Ok(drafts)
    }

    pub fn set_draft(
        &self,
        chat_id: &ChatId,
        text: &str,
        updated_at_ms: u64,
    ) -> Result<(), StorageError> {
        if text.is_empty() {
            let mut statement = self
                .conn
                .prepare_cached("DELETE FROM session_drafts WHERE session_id = ?1")?;

            statement.execute([chat_id.as_str()])?;

            return Ok(());
        }

        // Ignore drafts for unknown or deleted chats so foreign keys stay satisfied.
        let exists: Option<i64> = self
            .conn
            .prepare_cached("SELECT 1 FROM sessions WHERE session_id = ?1 LIMIT 1")?
            .query_row([chat_id.as_str()], |row| row.get(0))
            .optional()?;

        if exists != Some(1) {
            return Ok(());
        }

        let mut statement = self.conn.prepare_cached(
            "INSERT INTO session_drafts (session_id, text, updated_at_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(session_id) DO UPDATE SET
               text = excluded.text,
               updated_at_ms = excluded.updated_at_ms",
        )?;

        statement.execute(params![chat_id.as_str(), text, u64_to_i64(updated_at_ms)])?;

        Ok(())
    }

    pub fn get_preferences(&self) -> Result<AppPreferences, StorageError> {
        let mut preferences =
            self.read_merged_app_state(PREFERENCES_STATE_KEY, create_default_preferences())?;

        preferences.status_bar_items = normalize_status_bar_items(&preferences.status_bar_items);

        Ok(preferences)
    }

    pub fn get_desktop_ui_state(&self) -> Result<DesktopUiState, StorageError> {
        self.read_merged_app_state(DESKTOP_UI_STATE_KEY, create_default_desktop_ui_state())
    }

    pub fn get_persisted_app_state(&self) -> Result<PersistedAppState, StorageError> {
        Ok(PersistedAppState {
            preferences: self.get_preferences()?,
            desktop_ui: self.get_desktop_ui_state()?,
            drafts: self.get_all_drafts()?,
        })
    }

    pub fn patch_persisted_app_state(
        &self,
        preferences_patch: Option<AppPreferencesPatch>,
        desktop_ui_patch: Option<DesktopUiStatePatch>,
        updated_at_ms: u64,
    ) -> Result<PatchedAppState, StorageError> {
        let mut preferences = self.get_preferences()?;
        let mut desktop_ui = self.get_desktop_ui_state()?;

        let write_preferences = preferences_patch.is_some();
        let write_desktop_ui = desktop_ui_patch.is_some();

        if let Some(patch) = preferences_patch {
            preferences.apply_patch(patch);

            preferences.status_bar_items =
                normalize_status_bar_items(&preferences.status_bar_items);
        }

        if let Some(patch) = desktop_ui_patch {
            desktop_ui.apply_patch(patch);
        }

        self.savepoint(|| {
            if write_preferences {
                self.write_app_state_value(PREFERENCES_STATE_KEY, &preferences, updated_at_ms)?;
            }

            if write_desktop_ui {
                self.write_app_state_value(DESKTOP_UI_STATE_KEY, &desktop_ui, updated_at_ms)?;
            }

            Ok(())
        })?;

        Ok(PatchedAppState {
            preferences,
            desktop_ui,
        })
    }

    pub(super) fn write_app_state_value<T: Serialize + ?Sized>(
        &self,
        key: &str,
        value: &T,
        updated_at_ms: u64,
    ) -> Result<(), StorageError> {
        let value_json = serde_json::to_string(value)?;

        let mut statement = self.conn.prepare_cached(
            "INSERT INTO app_state (key, value_json, updated_at_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET
               value_json = excluded.value_json,
               updated_at_ms = excluded.updated_at_ms",
        )?;

        statement.execute(params![key, value_json, u64_to_i64(updated_at_ms)])?;

        Ok(())
    }

    fn read_merged_app_state<T>(&self, key: &str, fallback: T) -> Result<T, StorageError>
    where
        T: Serialize + DeserializeOwned,
    {
        let raw: Option<String> = self
            .conn
            .prepare_cached("SELECT value_json FROM app_state WHERE key = ?1")?
            .query_row([key], |row| row.get(0))
            .optional()?;

        let Some(raw) = raw else {
            return Ok(fallback);
        };

        let Ok(parsed_json) = serde_json::from_str::<Value>(&raw) else {
            return Ok(fallback);
        };

        let Ok(mut base_value) = serde_json::to_value(&fallback) else {
            return Ok(fallback);
        };

        if let (Value::Object(base_map), Value::Object(saved_map)) = (&mut base_value, parsed_json)
        {
            for (field, value) in saved_map {
                base_map.insert(field, value);
            }

            Ok(serde_json::from_value(base_value).unwrap_or(fallback))
        } else {
            Ok(fallback)
        }
    }
}
