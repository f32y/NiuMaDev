use std::collections::BTreeMap;

use nmd_base::id::{ChatId, WorkspaceId, is_valid_sha256_hex};
use nmd_protocol::chat::StoredComposerDraft;
use rusqlite::{OptionalExtension, Rows, params};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use tracing::warn;

use super::{DbRead, DbWrite, u64_to_i64};
use crate::error::StorageError;
use crate::mcp::PersistedMcpApprovals;
use crate::preferences::{AppPreferences, AppPreferencesPatch, create_default_preferences};

pub const PREFERENCES_STATE_KEY: &str = "preferences";
pub const MCP_APPROVALS_STATE_KEY: &str = "mcp_approvals";

const DRAFT_MEDIA_SOURCE_KIND: &str = "draft";
const DRAFT_MEDIA_SOURCE_KEY: &str = "draft";

fn collect_draft_rows(
    rows: &mut Rows<'_>,
) -> Result<BTreeMap<ChatId, StoredComposerDraft>, StorageError> {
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

impl DbRead<'_> {
    pub fn get_draft(&self, chat_id: &ChatId) -> Result<Option<StoredComposerDraft>, StorageError> {
        let mut statement = self
            .raw()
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

    pub fn get_app_state_raw(&self, key: &str) -> Result<Option<Value>, StorageError> {
        let mut statement = self
            .raw()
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

    pub fn get_preferences(&self) -> Result<AppPreferences, StorageError> {
        self.get_app_state_merged(PREFERENCES_STATE_KEY, create_default_preferences())
    }

    pub fn get_mcp_approvals(&self) -> Result<PersistedMcpApprovals, StorageError> {
        self.get_app_state_merged(MCP_APPROVALS_STATE_KEY, PersistedMcpApprovals::default())
    }

    pub fn list_drafts(&self) -> Result<BTreeMap<ChatId, StoredComposerDraft>, StorageError> {
        let mut statement = self.raw().prepare_cached(
            "SELECT d.chat_id, d.draft_json
             FROM chat_drafts d
             JOIN chats c ON c.chat_id = d.chat_id
             JOIN workspaces w ON w.id = c.workspace_id
             WHERE w.removed_at_ms IS NULL",
        )?;

        let mut rows = statement.query([])?;

        collect_draft_rows(&mut rows)
    }

    pub fn list_workspace_drafts(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<BTreeMap<ChatId, StoredComposerDraft>, StorageError> {
        let mut statement = self.raw().prepare_cached(
            "SELECT d.chat_id, d.draft_json
             FROM chat_drafts d
             JOIN chats c ON c.chat_id = d.chat_id
             WHERE c.workspace_id = ?1",
        )?;

        let mut rows = statement.query([workspace_id.as_str()])?;

        collect_draft_rows(&mut rows)
    }

    /// Reads a JSON object entry from `app_state`, deep-merging it over `fallback` and salvaging
    /// valid fields individually if any single field fails deserialization.
    pub fn get_app_state_merged<T>(&self, key: &str, fallback: T) -> Result<T, StorageError>
    where
        T: Serialize + DeserializeOwned,
    {
        let Some(saved_obj) = self.load_app_state_object(key)? else {
            return Ok(fallback);
        };

        let Value::Object(default_obj) = serde_json::to_value(&fallback)? else {
            return Ok(fallback);
        };

        let merged_obj = merge_app_state_objects(&default_obj, &saved_obj);

        if let Ok(parsed) = serde_json::from_value::<T>(Value::Object(merged_obj)) {
            return Ok(parsed);
        }

        let recovered =
            recover_app_state_object(key, &default_obj, &saved_obj, &mut |probe_value| {
                serde_json::from_value::<T>(probe_value).map(|_| ())
            });

        Ok(serde_json::from_value(Value::Object(recovered)).unwrap_or(fallback))
    }

    #[inline(never)]
    fn load_app_state_object(&self, key: &str) -> Result<Option<Map<String, Value>>, StorageError> {
        let Some(saved) = self.get_app_state_raw(key)? else {
            return Ok(None);
        };

        let Value::Object(saved_obj) = saved else {
            warn!(key, "app_state entry is not a JSON object; using defaults");

            return Ok(None);
        };

        Ok(Some(saved_obj))
    }
}

#[inline(never)]
fn merge_app_state_objects(
    default_obj: &Map<String, Value>,
    saved_obj: &Map<String, Value>,
) -> Map<String, Value> {
    let mut merged_obj = default_obj.clone();

    merge_json_object(&mut merged_obj, saved_obj);

    merged_obj
}

#[inline(never)]
fn recover_app_state_object(
    key: &str,
    default_obj: &Map<String, Value>,
    saved_obj: &Map<String, Value>,
    validate_probe: &mut dyn FnMut(Value) -> Result<(), serde_json::Error>,
) -> Map<String, Value> {
    // Fast-path deserialization failed: salvage every valid top-level field individually
    // so one corrupted field never resets unrelated user preferences.
    let mut recovered = default_obj.clone();

    for (field, saved_val) in saved_obj {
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

        match validate_probe(Value::Object(probe)) {
            Ok(()) => {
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

    recovered
}

impl DbWrite<'_> {
    pub fn set_draft(
        &mut self,
        chat_id: &ChatId,
        draft: &StoredComposerDraft,
        updated_at_ms: u64,
    ) -> Result<(), StorageError> {
        if draft.is_empty() {
            return self.delete_draft(chat_id);
        }

        let draft_json = serde_json::to_string(draft)?;

        self.transaction(|tx| {
            let mut statement = tx.raw().prepare_cached(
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

            tx.raw()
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
                let mut insert_ref = tx.raw().prepare_cached(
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

    pub fn delete_draft(&mut self, chat_id: &ChatId) -> Result<(), StorageError> {
        self.transaction(|tx| {
            tx.raw()
                .prepare_cached("DELETE FROM chat_drafts WHERE chat_id = ?1")?
                .execute([chat_id.as_str()])?;

            tx.raw()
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

    #[doc(hidden)]
    pub fn set_app_state_raw(
        &mut self,
        key: &str,
        value: &Value,
        updated_at_ms: u64,
    ) -> Result<(), StorageError> {
        self.write_app_state_value(key, value, updated_at_ms)
    }

    pub fn set_app_state_json<T: Serialize + ?Sized>(
        &mut self,
        key: &str,
        value: &T,
        updated_at_ms: u64,
    ) -> Result<(), StorageError> {
        self.write_app_state_value(key, value, updated_at_ms)
    }

    pub fn update_app_state_json<T, F>(
        &mut self,
        key: &str,
        fallback: T,
        updated_at_ms: u64,
        mutate: F,
    ) -> Result<T, StorageError>
    where
        T: Serialize + DeserializeOwned,
        F: FnOnce(&mut T),
    {
        self.transaction(|tx| {
            let mut value = tx.read().get_app_state_merged(key, fallback)?;

            mutate(&mut value);

            tx.write_app_state_value(key, &value, updated_at_ms)?;

            Ok(value)
        })
    }

    pub fn set_preferences(
        &mut self,
        preferences: &AppPreferences,
        updated_at_ms: u64,
    ) -> Result<(), StorageError> {
        self.write_app_state_value(PREFERENCES_STATE_KEY, preferences, updated_at_ms)
    }

    pub fn patch_preferences(
        &mut self,
        patch: AppPreferencesPatch,
        updated_at_ms: u64,
    ) -> Result<AppPreferences, StorageError> {
        self.update_app_state_json(
            PREFERENCES_STATE_KEY,
            create_default_preferences(),
            updated_at_ms,
            |preferences| preferences.apply_patch(patch),
        )
    }

    pub fn set_mcp_approvals(
        &mut self,
        approvals: &PersistedMcpApprovals,
        updated_at_ms: u64,
    ) -> Result<(), StorageError> {
        self.write_app_state_value(MCP_APPROVALS_STATE_KEY, approvals, updated_at_ms)
    }

    pub(super) fn write_app_state_value<T: Serialize + ?Sized>(
        &mut self,
        key: &str,
        value: &T,
        updated_at_ms: u64,
    ) -> Result<(), StorageError> {
        let value_json = serde_json::to_string(value)?;

        let mut statement = self.raw().prepare_cached(
            "INSERT INTO app_state (key, value_json, updated_at_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET
               value_json = excluded.value_json,
               updated_at_ms = excluded.updated_at_ms",
        )?;

        statement.execute(params![key, value_json, u64_to_i64(updated_at_ms)])?;

        Ok(())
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
