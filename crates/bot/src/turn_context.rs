//! Per-chat prompt context tracker implementing `nmd_chat::active_chat::PromptInjector`.
//! Injects the full Bot preamble on the first turn and compact incremental updates only when
//! `SOUL.md`, `MEMORY.md`, `memory/` topics, or pending notices change.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Weak};

use nmd_base::id::{BotId, ChatId, WorkspaceId};
use nmd_chat::ChatRuntime;
use nmd_chat::active_chat::PromptInjector;
use nmd_chat::agent_client::BoxFuture;
use nmd_protocol::bot::{BotCatalogSnapshot, BotRecord, BotSessionMeta, BotSessionMode};
use nmd_protocol::chat::TurnOutcome;
use nmd_storage::utils::sha256_hex;
use parking_lot::Mutex;
use tokio::sync::watch;
use tokio::task::spawn_blocking;

use crate::home::{read_bot_home_files, resolve_bot_home_dir};
use crate::preamble::{BotContextUpdateInput, build_bot_context_update, build_bot_preamble};

#[derive(Clone, Debug, PartialEq, Eq)]
struct DeliveredFingerprints {
    soul_hash: String,
    memory_hash: String,
    topics_hash: String,
}

#[derive(Clone, Debug)]
struct InFlightDelivery {
    bot_id: BotId,
    fingerprints: DeliveredFingerprints,
    delivered_restored_lines: Vec<String>,
    delivered_notes: Vec<String>,
}

#[derive(Clone, Debug, Default)]
struct ChatDeliveryState {
    delivered_preamble: bool,
    confirmed: Option<DeliveredFingerprints>,
    in_flight: Option<InFlightDelivery>,
}

#[derive(Default)]
struct TurnContextInner {
    chats: HashMap<ChatId, ChatDeliveryState>,
    pending_restored_memory: HashMap<BotId, Vec<String>>,
    pending_chat_notes: HashMap<ChatId, Vec<String>>,
}

/// Tracks delivered Bot context per chat and implements `PromptInjector` for `ChatRuntime`.
pub struct BotTurnContext {
    bots_root: PathBuf,
    catalog_rx: watch::Receiver<Arc<BotCatalogSnapshot>>,
    chat_runtime: Weak<ChatRuntime>,
    inner: Mutex<TurnContextInner>,
}

impl BotTurnContext {
    pub fn new(
        bots_root: PathBuf,
        catalog_rx: watch::Receiver<Arc<BotCatalogSnapshot>>,
        chat_runtime: Weak<ChatRuntime>,
    ) -> Self {
        Self {
            bots_root,
            catalog_rx,
            chat_runtime,
            inner: Mutex::new(TurnContextInner::default()),
        }
    }

    /// Queues restored `MEMORY.md` lines to notify the Bot on its next turn.
    pub fn record_restored_memory(&self, bot_id: &BotId, lines: Vec<String>) {
        if lines.is_empty() {
            return;
        }

        let mut inner = self.inner.lock();

        inner
            .pending_restored_memory
            .entry(bot_id.clone())
            .or_default()
            .extend(lines);
    }

    /// Queues a one-shot context note for `chat_id` (such as an answered item question).
    pub fn enqueue_chat_note(&self, chat_id: &ChatId, note: String) {
        let trimmed = note.trim();

        if trimmed.is_empty() {
            return;
        }

        let mut inner = self.inner.lock();

        inner
            .pending_chat_notes
            .entry(chat_id.clone())
            .or_default()
            .push(trimmed.to_string());
    }

    /// Clears tracked delivery state for a closed or deleted chat.
    pub fn clear_chat(&self, chat_id: &ChatId) {
        let mut inner = self.inner.lock();
        inner.chats.remove(chat_id);
        inner.pending_chat_notes.remove(chat_id);
    }

    /// Clears tracked pending notices for a deleted bot.
    pub fn clear_bot(&self, bot_id: &BotId) {
        self.inner.lock().pending_restored_memory.remove(bot_id);
    }

    fn find_bot_by_workspace(&self, workspace_id: &WorkspaceId) -> Option<BotRecord> {
        let catalog = self.catalog_rx.borrow();
        catalog
            .bots
            .iter()
            .find(|summary| &summary.bot.workspace_id == workspace_id)
            .map(|summary| summary.bot.clone())
    }

    fn resolve_session_meta(&self, chat_id: &ChatId) -> Option<BotSessionMeta> {
        self.chat_runtime
            .upgrade()
            .and_then(|rt| rt.get_active_chat(chat_id))
            .and_then(|active| active.bot_session().cloned())
    }
}

impl PromptInjector for BotTurnContext {
    fn prepare_prompt_prefix<'a>(
        &'a self,
        chat_id: &'a ChatId,
        workspace_id: &'a WorkspaceId,
        user_text: &'a str,
    ) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            // Slash commands must remain at position 0 so drivers recognize them cleanly.
            if user_text.trim_start().starts_with('/') {
                return None;
            }

            let session_meta = self.resolve_session_meta(chat_id);

            // Delegated worker sessions execute directly against a target directory's AGENTS.md
            // without Bot Home SOUL.md / MEMORY.md preamble injection.
            if session_meta
                .as_ref()
                .is_some_and(|meta| meta.is_worker_session)
            {
                return None;
            }

            let bot = self.find_bot_by_workspace(workspace_id)?;
            let bots_root = self.bots_root.clone();
            let slug = bot.slug.clone();

            let files = spawn_blocking(move || {
                let home_dir = resolve_bot_home_dir(&bots_root, &slug)?;
                read_bot_home_files(&home_dir)
            })
            .await
            .ok()?
            .ok()?;

            let fingerprints = DeliveredFingerprints {
                soul_hash: sha256_hex(files.soul.as_bytes()),
                memory_hash: sha256_hex(files.memory.as_bytes()),
                topics_hash: sha256_hex(files.memory_topics.join("\n").as_bytes()),
            };

            let mode = session_meta
                .map(|meta| meta.mode)
                .unwrap_or(BotSessionMode::Normal);
            let mut inner = self.inner.lock();
            let restored_lines = inner
                .pending_restored_memory
                .remove(&bot.id)
                .unwrap_or_default();
            let extra_notes = inner.pending_chat_notes.remove(chat_id).unwrap_or_default();

            let state = inner.chats.entry(chat_id.clone()).or_default();

            let prefix = if !state.delivered_preamble {
                Some(build_bot_preamble(
                    &bot,
                    &files,
                    mode,
                    &restored_lines,
                    &extra_notes,
                ))
            } else {
                let prev = state.confirmed.as_ref();
                let soul_changed = prev
                    .is_none_or(|p| p.soul_hash != fingerprints.soul_hash)
                    .then_some(files.soul.as_str());
                let memory_changed = prev
                    .is_none_or(|p| p.memory_hash != fingerprints.memory_hash)
                    .then_some(files.memory.as_str());
                let topics_changed = prev
                    .is_none_or(|p| p.topics_hash != fingerprints.topics_hash)
                    .then_some(files.memory_topics.as_slice());

                build_bot_context_update(BotContextUpdateInput {
                    updated_soul: soul_changed,
                    updated_memory: memory_changed,
                    updated_topics: topics_changed,
                    restored_memory_lines: &restored_lines,
                    extra_notes: &extra_notes,
                })
            };

            if prefix.is_some() {
                state.in_flight = Some(InFlightDelivery {
                    bot_id: bot.id,
                    fingerprints,
                    delivered_restored_lines: restored_lines,
                    delivered_notes: extra_notes,
                });
            }

            prefix
        })
    }

    fn on_turn_finished<'a>(
        &'a self,
        chat_id: &'a ChatId,
        _workspace_id: &'a WorkspaceId,
        outcome: TurnOutcome,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let mut inner = self.inner.lock();

            let Some(in_flight) = inner
                .chats
                .get_mut(chat_id)
                .and_then(|state| state.in_flight.take())
            else {
                return;
            };
            if outcome == TurnOutcome::Completed {
                if let Some(state) = inner.chats.get_mut(chat_id) {
                    state.delivered_preamble = true;
                    state.confirmed = Some(in_flight.fingerprints);
                }
                return;
            }

            // On failed or cancelled turns, re-queue notices so the retry turn delivers them.
            if !in_flight.delivered_restored_lines.is_empty() {
                let entry = inner
                    .pending_restored_memory
                    .entry(in_flight.bot_id)
                    .or_default();
                let mut restored = in_flight.delivered_restored_lines;
                restored.append(entry);
                *entry = restored;
            }

            if !in_flight.delivered_notes.is_empty() {
                let entry = inner.pending_chat_notes.entry(chat_id.clone()).or_default();
                let mut notes = in_flight.delivered_notes;
                notes.append(entry);
                *entry = notes;
            }
        })
    }
}
