//! SQLite persistence for `bot_items` and `bot_item_events` with optimistic version checking.

use std::collections::HashMap;

use nmd_base::FieldPatch;
use nmd_base::id::{BotId, BotItemId, ChatId};
use nmd_protocol::bot::{
    BotActorType, BotItemCreateInput, BotItemEventRecord, BotItemEventType, BotItemLink,
    BotItemQuestion, BotItemRecord, BotItemStatus, BotItemUpdateInput,
};
use rusqlite::{Result as SqliteResult, Row, params};
use serde_json::{Value, json};

use crate::database::bots::clamp_opt_limit;
use crate::database::query_helpers::{
    RowCursor, exec_cached, parse_json_logged, query_all, query_collect, query_opt, query_scalar,
};
use crate::database::{DbRead, DbWrite, i64_to_u64, u64_to_i64};
use crate::error::StorageError;

const BOT_ITEM_SELECT_COLUMNS: &str = "id, bot_id, number, origin_chat_id, title, description,
  done_means, status, wait_note, question_json, links_json, version, last_activity_ms,
  created_at_ms, updated_at_ms";

const BOT_ITEM_EVENT_SELECT_COLUMNS: &str =
    "id, item_id, event_type, actor_type, payload_json, created_at_ms";

fn map_bot_item_row(row: &Row<'_>) -> SqliteResult<BotItemRecord> {
    let mut c = RowCursor::new(row);
    let id: BotItemId = c.id()?;
    let bot_id: BotId = c.id()?;
    let number = c.u64_ms()?;
    let origin_chat_id: Option<ChatId> = c.opt_id()?;
    let title = c.text()?;
    let description = c.text()?;
    let done_means = c.text()?;
    let status_raw = c.text()?;
    let wait_note = c.opt_non_empty_text()?;
    let question: Option<BotItemQuestion> = c.opt_json("bot_items.question_json")?;
    let links: Vec<BotItemLink> = c.json_array("bot_items.links_json")?;
    let version = c.u64_ms()?.max(1);
    let last_activity_at_ms = c.u64_ms()?;
    let created_at_ms = c.u64_ms()?;
    let updated_at_ms = c.u64_ms()?;

    Ok(BotItemRecord {
        id,
        bot_id,
        number,
        origin_chat_id,
        title,
        description,
        done_means,
        status: BotItemStatus::parse(&status_raw).unwrap_or(BotItemStatus::Planned),
        wait_note,
        question,
        links,
        version,
        last_activity_at_ms,
        created_at_ms,
        updated_at_ms,
    })
}

fn map_bot_item_event_row(row: &Row<'_>) -> SqliteResult<BotItemEventRecord> {
    let mut c = RowCursor::new(row);
    let id: i64 = c.next()?;
    let item_id: BotItemId = c.id()?;
    let event_type_raw = c.text()?;
    let actor_type_raw = c.text()?;
    let payload_raw = c.text()?;
    let created_at_ms = c.u64_ms()?;
    let payload = parse_json_logged::<Value>(&payload_raw, "bot_item_events.payload_json")
        .unwrap_or_else(|| json!({}));

    Ok(BotItemEventRecord {
        id,
        item_id,
        event_type: BotItemEventType::parse(&event_type_raw),
        actor_type: BotActorType::parse(&actor_type_raw),
        payload,
        created_at_ms,
    })
}

fn check_expected_version(
    item: &BotItemRecord,
    expected_version: Option<u64>,
) -> Result<(), StorageError> {
    if let Some(expected) = expected_version
        && item.version != expected
    {
        return Err(StorageError::Conflict(format!(
            "bot item #{} version mismatch (expected {}, current {})",
            item.number, expected, item.version
        )));
    }

    Ok(())
}

/// Applies `input` onto `item` in memory, bumps its version and timestamps when changed, and
/// returns the audit timeline events to append (empty when `input` was a no-op).
fn apply_bot_item_update(
    item: &mut BotItemRecord,
    input: BotItemUpdateInput,
) -> Result<Vec<(BotItemEventType, Value)>, StorageError> {
    check_expected_version(item, input.expected_version)?;

    let prev_status = item.status;
    let mut mutated = false;

    if let Some(title) = input.title {
        let trimmed = title.trim().to_string();

        if trimmed.is_empty() {
            return Err(StorageError::InvalidInput(
                "bot item title cannot be empty".to_string(),
            ));
        }
        if trimmed != item.title {
            item.title = trimmed;
            mutated = true;
        }
    }

    if let Some(description) = input.description
        && description != item.description
    {
        item.description = description;
        mutated = true;
    }

    if let Some(done_means) = input.done_means
        && done_means != item.done_means
    {
        item.done_means = done_means;
        mutated = true;
    }

    let status_changed = input.status.is_some_and(|next| next != prev_status);

    if let Some(status) = input.status {
        item.status = status;
        if status != prev_status {
            mutated = true;
        }
    }

    let mut next_wait_note = item.wait_note.clone();
    input.wait_note.apply_to(&mut next_wait_note);

    if next_wait_note != item.wait_note {
        item.wait_note = next_wait_note;
        mutated = true;
    }

    let new_question = match &input.question {
        FieldPatch::Set(question) => Some(question.clone()),
        _ => None,
    };

    let mut next_question = item.question.clone();
    input.question.apply_to(&mut next_question);

    if next_question != item.question {
        item.question = next_question;
        mutated = true;
    }

    let mut added_links = Vec::new();

    for link in input.append_links {
        if !item.links.contains(&link) {
            item.links.push(link.clone());
            added_links.push(link);
            mutated = true;
        }
    }

    let comment_text = input
        .comment
        .map(|raw| raw.trim().to_string())
        .filter(|raw| !raw.is_empty());

    if comment_text.is_some() {
        mutated = true;
    }
    if !mutated {
        return Ok(Vec::new());
    }

    item.version = item.version.saturating_add(1);
    item.last_activity_at_ms = input.now_ms;
    item.updated_at_ms = input.now_ms;

    let mut events = Vec::new();

    if status_changed {
        events.push((
            BotItemEventType::StatusChanged,
            json!({
                "from": prev_status.as_str(),
                "to": item.status.as_str(),
                "waitNote": item.wait_note,
            }),
        ));
    }

    if let Some(comment) = comment_text {
        events.push((BotItemEventType::Comment, json!({ "text": comment })));
    }

    if let Some(question) = new_question {
        events.push((
            BotItemEventType::Asked,
            json!({ "ask": question.ask, "options": question.options }),
        ));
    }

    if !added_links.is_empty() {
        events.push((BotItemEventType::Linked, json!({ "links": added_links })));
    }

    if events.is_empty() {
        events.push((
            BotItemEventType::Updated,
            json!({ "version": item.version }),
        ));
    }

    Ok(events)
}

impl DbRead<'_> {
    pub fn list_bot_items(
        &self,
        bot_id: Option<&BotId>,
        status: Option<BotItemStatus>,
        limit: Option<usize>,
    ) -> Result<Vec<BotItemRecord>, StorageError> {
        let sql = format!(
            "SELECT {BOT_ITEM_SELECT_COLUMNS}
             FROM bot_items
             WHERE (?1 IS NULL OR bot_id = ?1)
               AND (?2 IS NULL OR status = ?2)
             ORDER BY updated_at_ms DESC, number DESC
             LIMIT ?3"
        );

        query_all(
            self.raw(),
            &sql,
            params![
                bot_id.map(BotId::as_str),
                status.map(BotItemStatus::as_str),
                clamp_opt_limit(limit),
            ],
            map_bot_item_row,
        )
    }

    pub fn get_bot_item(&self, item_id: &BotItemId) -> Result<Option<BotItemRecord>, StorageError> {
        let sql = format!("SELECT {BOT_ITEM_SELECT_COLUMNS} FROM bot_items WHERE id = ?1");
        query_opt(self.raw(), &sql, [item_id.as_str()], map_bot_item_row)
    }

    pub fn get_bot_item_by_number(
        &self,
        bot_id: &BotId,
        number: u64,
    ) -> Result<Option<BotItemRecord>, StorageError> {
        let sql = format!(
            "SELECT {BOT_ITEM_SELECT_COLUMNS}
             FROM bot_items
             WHERE bot_id = ?1 AND number = ?2"
        );

        query_opt(
            self.raw(),
            &sql,
            params![bot_id.as_str(), u64_to_i64(number)],
            map_bot_item_row,
        )
    }

    pub fn list_bot_item_events(
        &self,
        item_id: &BotItemId,
        limit: Option<usize>,
    ) -> Result<Vec<BotItemEventRecord>, StorageError> {
        let sql = format!(
            "SELECT {BOT_ITEM_EVENT_SELECT_COLUMNS}
             FROM bot_item_events
             WHERE item_id = ?1
             ORDER BY id ASC
             LIMIT ?2"
        );

        query_all(
            self.raw(),
            &sql,
            params![item_id.as_str(), clamp_opt_limit(limit)],
            map_bot_item_event_row,
        )
    }

    /// Returns the count of `needs_you` items grouped by `BotId`.
    pub fn count_bot_needs_you_items(&self) -> Result<HashMap<BotId, u32>, StorageError> {
        query_collect(
            self.raw(),
            "SELECT bot_id, COUNT(*) FROM bot_items WHERE status = 'needs_you' GROUP BY bot_id",
            [],
            |row| {
                let mut c = RowCursor::new(row);
                let bot_id: BotId = c.id()?;
                let count: i64 = c.next()?;
                Ok((bot_id, u32::try_from(count).unwrap_or(u32::MAX)))
            },
        )
    }
}

impl DbWrite<'_> {
    pub fn create_bot_item(
        &mut self,
        input: BotItemCreateInput,
    ) -> Result<BotItemRecord, StorageError> {
        let title = input.title.trim().to_string();

        if title.is_empty() {
            return Err(StorageError::InvalidInput(
                "bot item title cannot be empty".to_string(),
            ));
        }

        self.transaction(|tx| {
            let next_number: i64 = query_scalar(
                tx.raw(),
                "SELECT COALESCE(MAX(number), 0) + 1 FROM bot_items WHERE bot_id = ?1",
                [input.bot_id.as_str()],
            )?;

            let question_json = input
                .question
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?;

            let links_json = serde_json::to_string(&input.links)?;

            exec_cached(
                tx.raw(),
                "INSERT INTO bot_items (
                   id, bot_id, number, origin_chat_id, title, description, done_means,
                   status, wait_note, question_json, links_json, version, last_activity_ms,
                   created_at_ms, updated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 1, ?12, ?12, ?12)",
                params![
                    input.id.as_str(),
                    input.bot_id.as_str(),
                    next_number,
                    input.origin_chat_id.as_deref(),
                    title,
                    input.description,
                    input.done_means,
                    input.status.as_str(),
                    input.wait_note.as_deref(),
                    question_json.as_deref(),
                    links_json,
                    u64_to_i64(input.now_ms),
                ],
            )?;

            tx.insert_bot_item_event(
                &input.id,
                BotItemEventType::Created,
                input.actor_type,
                &json!({ "title": title, "status": input.status.as_str() }),
                input.now_ms,
            )?;

            if let Some(question) = &input.question {
                tx.insert_bot_item_event(
                    &input.id,
                    BotItemEventType::Asked,
                    input.actor_type,
                    &json!({ "ask": question.ask, "options": question.options }),
                    input.now_ms,
                )?;
            }

            Ok(BotItemRecord {
                id: input.id,
                bot_id: input.bot_id,
                number: i64_to_u64(next_number),
                origin_chat_id: input.origin_chat_id,
                title,
                description: input.description,
                done_means: input.done_means,
                status: input.status,
                wait_note: input.wait_note,
                question: input.question,
                links: input.links,
                version: 1,
                last_activity_at_ms: input.now_ms,
                created_at_ms: input.now_ms,
                updated_at_ms: input.now_ms,
            })
        })
    }

    /// Updates a Bot item inside a savepoint, rejecting stale `expected_version` with
    /// `StorageError::Conflict`, incrementing `version`, and appending audit timeline events.
    pub fn update_bot_item(
        &mut self,
        item_id: &BotItemId,
        input: BotItemUpdateInput,
    ) -> Result<BotItemRecord, StorageError> {
        let actor = input.actor_type.unwrap_or(BotActorType::Bot);
        let now_ms = input.now_ms;

        self.transaction(|tx| {
            let mut item = tx
                .read()
                .get_bot_item(item_id)?
                .ok_or_else(|| StorageError::NotFound(format!("bot item `{item_id}` not found")))?;

            let events = apply_bot_item_update(&mut item, input)?;

            if events.is_empty() {
                return Ok(item);
            }

            let question_json = item
                .question
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?;

            let links_json = serde_json::to_string(&item.links)?;

            exec_cached(
                tx.raw(),
                "UPDATE bot_items
                 SET title = ?1, description = ?2, done_means = ?3, status = ?4,
                     wait_note = ?5, question_json = ?6, links_json = ?7, version = ?8,
                     last_activity_ms = ?9, updated_at_ms = ?9
                 WHERE id = ?10",
                params![
                    item.title,
                    item.description,
                    item.done_means,
                    item.status.as_str(),
                    item.wait_note.as_deref(),
                    question_json.as_deref(),
                    links_json,
                    u64_to_i64(item.version),
                    u64_to_i64(item.updated_at_ms),
                    item.id.as_str(),
                ],
            )?;

            for (event_type, payload) in events {
                tx.insert_bot_item_event(&item.id, event_type, actor, &payload, now_ms)?;
            }

            Ok(item)
        })
    }

    /// Records the owner's answer on a `NeedsYou` item, transitions it back to `Working`,
    /// bumps `version`, and logs an `Answered` timeline event.
    pub fn answer_bot_item_question(
        &mut self,
        item_id: &BotItemId,
        answer_text: &str,
        expected_version: Option<u64>,
        now_ms: u64,
    ) -> Result<BotItemRecord, StorageError> {
        let trimmed = answer_text.trim().to_string();

        if trimmed.is_empty() {
            return Err(StorageError::InvalidInput(
                "answer text cannot be empty".to_string(),
            ));
        }

        self.transaction(|tx| {
            let mut item = tx
                .read()
                .get_bot_item(item_id)?
                .ok_or_else(|| StorageError::NotFound(format!("bot item `{item_id}` not found")))?;

            check_expected_version(&item, expected_version)?;

            if item.status != BotItemStatus::NeedsYou {
                return Err(StorageError::InvalidInput(format!(
                    "bot item #{} is `{}` and cannot be answered (requires `needs_you`)",
                    item.number,
                    item.status.as_str()
                )));
            }

            let mut question = item.question.take().unwrap_or(BotItemQuestion {
                ask: String::new(),
                options: Vec::new(),
                answered_text: None,
                answered_at_ms: None,
            });
            question.answered_text = Some(trimmed.clone());
            question.answered_at_ms = Some(now_ms);

            let prev_status = item.status;
            item.question = Some(question);
            item.status = BotItemStatus::Working;
            item.version = item.version.saturating_add(1);
            item.last_activity_at_ms = now_ms;
            item.updated_at_ms = now_ms;

            let question_json = item
                .question
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?;

            exec_cached(
                tx.raw(),
                "UPDATE bot_items
                 SET status = ?1, question_json = ?2, version = ?3,
                     last_activity_ms = ?4, updated_at_ms = ?4
                 WHERE id = ?5",
                params![
                    item.status.as_str(),
                    question_json.as_deref(),
                    u64_to_i64(item.version),
                    u64_to_i64(now_ms),
                    item.id.as_str(),
                ],
            )?;

            tx.insert_bot_item_event(
                &item.id,
                BotItemEventType::Answered,
                BotActorType::Owner,
                &json!({
                    "answer": trimmed,
                    "fromStatus": prev_status.as_str(),
                    "toStatus": item.status.as_str(),
                }),
                now_ms,
            )?;

            Ok(item)
        })
    }

    fn insert_bot_item_event(
        &mut self,
        item_id: &BotItemId,
        event_type: BotItemEventType,
        actor_type: BotActorType,
        payload: &Value,
        created_at_ms: u64,
    ) -> Result<i64, StorageError> {
        let payload_json = serde_json::to_string(payload)?;

        exec_cached(
            self.raw(),
            "INSERT INTO bot_item_events (item_id, event_type, actor_type, payload_json, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                item_id.as_str(),
                event_type.as_str(),
                actor_type.as_str(),
                payload_json,
                u64_to_i64(created_at_ms),
            ],
        )?;

        Ok(self.raw().last_insert_rowid())
    }
}

#[cfg(test)]
mod tests {
    use nmd_base::FieldPatch;
    use nmd_base::id::{BotId, BotItemId, WorkspaceId};
    use nmd_protocol::bot::{
        BotActorType, BotItemCreateInput, BotItemQuestion, BotItemStatus, BotItemUpdateInput,
        BotRecord,
    };
    use nmd_protocol::provider::ProviderType;
    use nmd_protocol::workspace::WorkspaceType;
    use serde_json::json;

    use crate::database::Database;
    use crate::error::StorageError;
    use crate::provider::ProviderConfig;
    use crate::records::WorkspaceConfig;
    use crate::secret_cipher::SecretCipher;

    #[test]
    fn answer_bot_item_question_rejects_non_needs_you_statuses() {
        let cipher = SecretCipher::ephemeral();
        let provider = ProviderConfig::test("claude", "Claude", ProviderType::Claude);

        let ws = WorkspaceConfig {
            id: WorkspaceId::from("ws-bot-guard"),
            name: "Guard Bot".to_string(),
            root_path: "/bots/guard".to_string(),
            additional_dirs: Vec::new(),
            trust_policy: None,
            default_provider_id: Some(provider.id.clone()),
            workspace_type: WorkspaceType::BotHome,
            bot_id: Some(BotId::from("bot-guard")),
            temporary: false,
            pinned: false,
            created_at_ms: 100,
            updated_at_ms: 100,
        };

        let bot = BotRecord {
            id: BotId::from("bot-guard"),
            name: "Guard".to_string(),
            slug: "guard".to_string(),
            workspace_id: ws.id.clone(),
            provider_id: provider.id.clone(),
            model_override: None,
            thought_level_override: None,
            permission_mode: None,
            avatar_emoji: None,
            avatar_color: None,
            home_chat_id: None,
            first_run: false,
            paused: false,
            sort_order: 0,
            config: json!({}),
            created_at_ms: 100,
            updated_at_ms: 100,
        };

        let _ = Database::open_in_memory_and_hydrate(|tx| {
            tx.save_provider_with_secrets(&provider, &cipher, 100)?;
            tx.create_bot_with_home_workspace(&ws, &bot)?;

            let item = tx.create_bot_item(BotItemCreateInput {
                id: BotItemId::from("item-guard"),
                bot_id: bot.id.clone(),
                origin_chat_id: None,
                title: "Ship build".to_string(),
                description: String::new(),
                done_means: String::new(),
                status: BotItemStatus::Planned,
                wait_note: None,
                question: None,
                links: Vec::new(),
                actor_type: BotActorType::Bot,
                now_ms: 200,
            })?;

            // Planned, Working, Waiting, Done, and Canceled must all reject answers.
            for (idx, status) in [
                BotItemStatus::Planned,
                BotItemStatus::Working,
                BotItemStatus::Waiting,
                BotItemStatus::Done,
                BotItemStatus::Canceled,
            ]
            .into_iter()
            .enumerate()
            {
                let ts = 300 + (idx as u64) * 10;

                if idx > 0 {
                    tx.update_bot_item(
                        &item.id,
                        BotItemUpdateInput {
                            status: Some(status),
                            now_ms: ts,
                            ..BotItemUpdateInput::default()
                        },
                    )?;
                }

                let before = tx.read().get_bot_item(&item.id)?.expect("item exists");
                let err = tx.answer_bot_item_question(&item.id, "Proceed", None, ts + 1);

                assert!(
                    matches!(err, Err(StorageError::InvalidInput(_))),
                    "status {status:?} must reject answer_bot_item_question, got {err:?}"
                );

                let after = tx.read().get_bot_item(&item.id)?.expect("item exists");
                assert_eq!(after.status, status);
                assert_eq!(after.version, before.version);
            }

            // Transitioning to NeedsYou permits answering once, and a second answer is rejected.
            let needs_you = tx.update_bot_item(
                &item.id,
                BotItemUpdateInput {
                    status: Some(BotItemStatus::NeedsYou),
                    question: FieldPatch::Set(BotItemQuestion {
                        ask: "Deploy now?".to_string(),
                        options: vec!["Yes".to_string()],
                        answered_text: None,
                        answered_at_ms: None,
                    }),
                    now_ms: 500,
                    ..BotItemUpdateInput::default()
                },
            )?;
            let answered =
                tx.answer_bot_item_question(&item.id, "Yes", Some(needs_you.version), 600)?;
            assert_eq!(answered.status, BotItemStatus::Working);

            let second = tx.answer_bot_item_question(&item.id, "Again", None, 700);
            assert!(matches!(second, Err(StorageError::InvalidInput(_))));

            Ok(())
        })
        .expect("storage test");
    }
}
