use std::collections::BTreeMap;

use nmd_protocol::chat::StoredComposerDraft;
use nmd_protocol::id::{ChatId, is_valid_sha256_hex};
use nmd_protocol::mcp::PersistedMcpApprovals;
use nmd_protocol::state::{
    AppPreferences, AppPreferencesPatch, DesktopUiState, DesktopUiStatePatch, PatchedAppState,
    PersistedAppState, create_default_desktop_ui_state, create_default_preferences,
};
use rusqlite::{OptionalExtension, params};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use tracing::warn;

use super::{SqliteDatabase, u64_to_i64};
use crate::error::StorageError;

pub const PREFERENCES_STATE_KEY: &str = "preferences";
pub const DESKTOP_UI_STATE_KEY: &str = "desktop_ui";
pub const MCP_APPROVALS_STATE_KEY: &str = "mcp_approvals";

const DRAFT_MEDIA_SOURCE_KIND: &str = "draft";
const DRAFT_MEDIA_SOURCE_KEY: &str = "draft";

impl SqliteDatabase {
    pub fn get_draft(&self, chat_id: &ChatId) -> Result<Option<StoredComposerDraft>, StorageError> {
        let mut statement = self
            .conn
            .prepare_cached("SELECT draft_json FROM chat_drafts WHERE chat_id = ?1")?;

        let raw: Option<String> = statement
            .query_row([chat_id.as_str()], |row| row.get(0))
            .optional()?;

        let Some(raw) = raw else {
            return Ok(None);
        };

        match serde_json::from_str::<StoredComposerDraft>(&raw) {
            Ok(draft) if !draft.is_empty() => Ok(Some(draft)),
            Ok(_) => Ok(None),
            Err(error) => {
                warn!(chat_id = %chat_id, %error, "ignoring corrupted chat_drafts.draft_json");

                Ok(None)
            }
        }
    }

    pub fn set_draft(
        &self,
        chat_id: &ChatId,
        draft: &StoredComposerDraft,
        updated_at_ms: u64,
    ) -> Result<(), StorageError> {
        if draft.is_empty() {
            return self.delete_draft(chat_id);
        }

        let draft_json = serde_json::to_string(draft)?;

        self.savepoint(|| {
            let mut statement = self.conn.prepare_cached(
                "INSERT INTO chat_drafts (chat_id, draft_json, updated_at_ms)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(chat_id) DO UPDATE SET
                   draft_json = excluded.draft_json,
                   updated_at_ms = excluded.updated_at_ms",
            )?;

            statement.execute(params![
                chat_id.as_str(),
                draft_json,
                u64_to_i64(updated_at_ms)
            ])?;

            self.conn
                .prepare_cached(
                    "DELETE FROM transcript_media_refs
                     WHERE chat_id = ?1 AND source_kind = ?2 AND source_key = ?3",
                )?
                .execute(params![
                    chat_id.as_str(),
                    DRAFT_MEDIA_SOURCE_KIND,
                    DRAFT_MEDIA_SOURCE_KEY
                ])?;

            if !draft.attachments.is_empty() {
                let mut insert_ref = self.conn.prepare_cached(
                    "INSERT OR IGNORE INTO transcript_media_refs (
                       chat_id, source_kind, source_key, media_kind, media_id
                     ) VALUES (?1, ?2, ?3, 'blob', ?4)",
                )?;

                for attachment in &draft.attachments {
                    if is_valid_sha256_hex(attachment.blob_id.as_str()) {
                        insert_ref.execute(params![
                            chat_id.as_str(),
                            DRAFT_MEDIA_SOURCE_KIND,
                            DRAFT_MEDIA_SOURCE_KEY,
                            attachment.blob_id.as_str(),
                        ])?;
                    }
                }
            }

            Ok(())
        })
    }

    pub fn delete_draft(&self, chat_id: &ChatId) -> Result<(), StorageError> {
        self.savepoint(|| {
            self.conn
                .prepare_cached("DELETE FROM chat_drafts WHERE chat_id = ?1")?
                .execute([chat_id.as_str()])?;

            self.conn
                .prepare_cached(
                    "DELETE FROM transcript_media_refs
                     WHERE chat_id = ?1 AND source_kind = ?2 AND source_key = ?3",
                )?
                .execute(params![
                    chat_id.as_str(),
                    DRAFT_MEDIA_SOURCE_KIND,
                    DRAFT_MEDIA_SOURCE_KEY
                ])?;

            Ok(())
        })
    }

    pub fn get_app_state_raw(&self, key: &str) -> Result<Option<Value>, StorageError> {
        let mut statement = self
            .conn
            .prepare_cached("SELECT value_json FROM app_state WHERE key = ?1")?;

        let raw: Option<String> = statement.query_row([key], |row| row.get(0)).optional()?;

        let Some(raw) = raw else {
            return Ok(None);
        };

        match serde_json::from_str::<Value>(&raw) {
            Ok(value) => Ok(Some(value)),
            Err(error) => {
                warn!(key, %error, "ignoring corrupted app_state.value_json");

                Ok(None)
            }
        }
    }

    #[doc(hidden)]
    pub fn set_app_state_raw(
        &self,
        key: &str,
        value: &Value,
        updated_at_ms: u64,
    ) -> Result<(), StorageError> {
        self.write_app_state_value(key, value, updated_at_ms)
    }

    pub fn delete_app_state_key(&self, key: &str) -> Result<bool, StorageError> {
        let mut statement = self
            .conn
            .prepare_cached("DELETE FROM app_state WHERE key = ?1")?;

        let changes = statement.execute([key])?;

        Ok(changes > 0)
    }

    pub fn get_preferences(&self) -> Result<AppPreferences, StorageError> {
        self.read_merged_app_state(PREFERENCES_STATE_KEY, create_default_preferences())
    }

    pub fn set_preferences(
        &self,
        preferences: &AppPreferences,
        updated_at_ms: u64,
    ) -> Result<(), StorageError> {
        self.write_app_state_value(PREFERENCES_STATE_KEY, preferences, updated_at_ms)
    }

    pub fn get_desktop_ui_state(&self) -> Result<DesktopUiState, StorageError> {
        self.read_merged_app_state(DESKTOP_UI_STATE_KEY, create_default_desktop_ui_state())
    }

    pub fn set_desktop_ui_state(
        &self,
        state: &DesktopUiState,
        updated_at_ms: u64,
    ) -> Result<(), StorageError> {
        self.write_app_state_value(DESKTOP_UI_STATE_KEY, state, updated_at_ms)
    }

    pub fn get_mcp_approvals(&self) -> Result<PersistedMcpApprovals, StorageError> {
        self.read_merged_app_state(MCP_APPROVALS_STATE_KEY, PersistedMcpApprovals::default())
    }

    pub fn set_mcp_approvals(
        &self,
        approvals: &PersistedMcpApprovals,
        updated_at_ms: u64,
    ) -> Result<(), StorageError> {
        self.write_app_state_value(MCP_APPROVALS_STATE_KEY, approvals, updated_at_ms)
    }

    pub fn list_drafts(&self) -> Result<BTreeMap<ChatId, StoredComposerDraft>, StorageError> {
        let mut statement = self
            .conn
            .prepare_cached("SELECT chat_id, draft_json FROM chat_drafts")?;

        let mut rows = statement.query([])?;
        let mut drafts = BTreeMap::new();

        while let Some(row) = rows.next()? {
            let chat_id: String = row.get(0)?;
            let raw: String = row.get(1)?;

            match serde_json::from_str::<StoredComposerDraft>(&raw) {
                Ok(draft) if !draft.is_empty() => {
                    drafts.insert(ChatId::from(chat_id), draft);
                }
                Ok(_) => {}
                Err(error) => {
                    warn!(chat_id = %chat_id, %error, "ignoring corrupted chat_drafts.draft_json");
                }
            }
        }

        Ok(drafts)
    }

    pub fn get_persisted_app_state(&self) -> Result<PersistedAppState, StorageError> {
        Ok(PersistedAppState {
            preferences: self.get_preferences()?,
            desktop_ui: self.get_desktop_ui_state()?,
            drafts: self.list_drafts()?,
        })
    }

    pub fn set_persisted_app_state(
        &self,
        state: &PersistedAppState,
        updated_at_ms: u64,
    ) -> Result<(), StorageError> {
        self.savepoint(|| {
            self.set_preferences(&state.preferences, updated_at_ms)?;
            self.set_desktop_ui_state(&state.desktop_ui, updated_at_ms)?;

            Ok(())
        })
    }

    pub fn patch_persisted_app_state(
        &self,
        preferences_patch: Option<AppPreferencesPatch>,
        desktop_ui_patch: Option<DesktopUiStatePatch>,
        updated_at_ms: u64,
    ) -> Result<PatchedAppState, StorageError> {
        self.savepoint(|| {
            let mut preferences = self.get_preferences()?;

            if let Some(patch) = preferences_patch {
                preferences.apply_patch(patch);

                self.set_preferences(&preferences, updated_at_ms)?;
            }

            let mut desktop_ui = self.get_desktop_ui_state()?;

            if let Some(patch) = desktop_ui_patch {
                desktop_ui.apply_patch(patch);

                self.set_desktop_ui_state(&desktop_ui, updated_at_ms)?;
            }

            Ok(PatchedAppState {
                preferences,
                desktop_ui,
            })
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
        let Some(saved) = self.get_app_state_raw(key)? else {
            return Ok(fallback);
        };

        let Value::Object(saved_obj) = saved else {
            warn!(key, "app_state entry is not a JSON object; using defaults");

            return Ok(fallback);
        };

        let default_value = serde_json::to_value(&fallback)?;

        let Value::Object(default_obj) = default_value else {
            return Ok(fallback);
        };

        let mut merged_obj = default_obj.clone();

        merge_json_object(&mut merged_obj, &saved_obj);

        if let Ok(parsed) = serde_json::from_value::<T>(Value::Object(merged_obj)) {
            return Ok(parsed);
        }

        // Fast-path deserialization failed: salvage every valid top-level field individually
        // so one corrupted field never resets unrelated user preferences.
        let mut recovered = default_obj.clone();

        for (field, saved_val) in &saved_obj {
            let mut probe = default_obj.clone();

            if let (Some(Value::Object(def_nested)), Value::Object(saved_nested)) =
                (probe.get_mut(field), saved_val)
            {
                let mut nested = def_nested.clone();

                merge_json_object(&mut nested, saved_nested);

                probe.insert(field.clone(), Value::Object(nested));
            } else {
                probe.insert(field.clone(), saved_val.clone());
            }

            match serde_json::from_value::<T>(Value::Object(probe)) {
                Ok(_) => {
                    if let (Some(Value::Object(rec_nested)), Value::Object(saved_nested)) =
                        (recovered.get_mut(field), saved_val)
                    {
                        merge_json_object(rec_nested, saved_nested);
                    } else {
                        recovered.insert(field.clone(), saved_val.clone());
                    }
                }
                Err(error) => {
                    warn!(
                        state_key = key,
                        field = %field,
                        %error,
                        "falling back corrupted app_state field to default"
                    );
                }
            }
        }

        Ok(serde_json::from_value(Value::Object(recovered)).unwrap_or(fallback))
    }
}

fn merge_json_object(target: &mut Map<String, Value>, patch: &Map<String, Value>) {
    for (key, value) in patch {
        if let (Some(Value::Object(target_nested)), Value::Object(patch_nested)) =
            (target.get_mut(key), value)
        {
            merge_json_object(target_nested, patch_nested);
        } else {
            target.insert(key.clone(), value.clone());
        }
    }
}
