//! Dialect plugin specialization for ACP agents (Antigravity, OpenCode, and generic ACP).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gpui_tokio::spawn_blocking;
use nmd_agent_core::agent_client::{BoxFuture, ClientEvent, LoadedSubagentHistory, SubagentDelta};
use nmd_agent_core::error::ChatError;
use nmd_base::id::SubagentId;
use nmd_protocol::chat::SubagentStatus;
use nmd_protocol::provider::ProviderType;
use parking_lot::Mutex;
use serde_json::{Map, Value};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::sleep;

use crate::acp::background_tasks::{
    AntigravityBackgroundTaskObserver, read_antigravity_session_notification_texts,
};
use crate::acp::normalize::normalize_session_update_params;
use crate::acp::subagent_dialects::normalize_opencode_child_update;
use crate::acp::subagent_loader::{
    AntigravitySubagentObserver, discover_antigravity_brain_subagent_ids,
    discover_antigravity_brain_subagents, load_antigravity_subagent_history,
    read_antigravity_cached_session_title, resolve_antigravity_roots,
};

const ANTIGRAVITY_TITLE_POLL_DELAYS_MS: &[u64] = &[2_000, 3_000];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AcpDialect {
    Antigravity,
    OpenCode,
    Generic,
}

#[derive(Default)]
pub(crate) struct DialectUpdateOutcome {
    pub(crate) before: Vec<ClientEvent>,
    pub(crate) after: Vec<ClientEvent>,
    pub(crate) subagent_events: Vec<ClientEvent>,
    pub(crate) should_scan_brain: bool,
}

/// Provider-specific dialect hooks plugged into [`crate::acp::AcpClient`] so the core ACP
/// transport and RPC lifecycle remain dialect-agnostic.
pub(crate) trait AcpDialectPlugin: Send + Sync {
    #[cfg(any(test, feature = "test-support"))]
    fn dialect(&self) -> AcpDialect;

    fn provider_type(&self) -> ProviderType {
        ProviderType::Acp
    }

    fn initialize_meta(&self) -> Option<Map<String, Value>> {
        None
    }

    fn reset_for_session(&self, _session_id: &str, _capture_baseline: bool) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn on_replay_finished(&self) {}

    fn observe_session_update(
        &self,
        _update: &Map<String, Value>,
        _normalized: &[ClientEvent],
        _replaying: bool,
    ) -> DialectUpdateOutcome {
        DialectUpdateOutcome::default()
    }

    fn trigger_background_scan(
        &self,
        _session_id: String,
        _events_tx: mpsc::UnboundedSender<ClientEvent>,
    ) {
    }

    fn handle_custom_notification(
        &self,
        _method: &str,
        _params: &Value,
        _events_tx: &mpsc::UnboundedSender<ClientEvent>,
    ) -> bool {
        false
    }

    fn on_live_title_emitted(&self, _title: &str) {}

    fn on_prompt_finished<'a>(
        &'a self,
        _session_id: &'a str,
        _events_tx: &'a mpsc::UnboundedSender<ClientEvent>,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    fn poll_background_work<'a>(
        &'a self,
        _session_id: &'a str,
        _events_tx: &'a mpsc::UnboundedSender<ClientEvent>,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    fn load_subagent_history(
        &self,
        _parent_session_id: String,
        _subagent_id: SubagentId,
    ) -> BoxFuture<'_, Result<Option<LoadedSubagentHistory>, ChatError>> {
        Box::pin(async { Ok(None) })
    }

    fn close(&self) {}
}

pub(crate) fn create_dialect_plugin(
    dialect: AcpDialect,
    env_overrides: &BTreeMap<String, String>,
) -> Arc<dyn AcpDialectPlugin> {
    match dialect {
        AcpDialect::Antigravity => Arc::new(AntigravityDialectPlugin::new(env_overrides)),
        AcpDialect::OpenCode => Arc::new(OpenCodeDialectPlugin),
        AcpDialect::Generic => Arc::new(GenericAcpDialectPlugin),
    }
}

struct GenericAcpDialectPlugin;

impl AcpDialectPlugin for GenericAcpDialectPlugin {
    #[cfg(any(test, feature = "test-support"))]
    fn dialect(&self) -> AcpDialect {
        AcpDialect::Generic
    }

    fn handle_custom_notification(
        &self,
        method: &str,
        params: &Value,
        events_tx: &mpsc::UnboundedSender<ClientEvent>,
    ) -> bool {
        handle_child_update_notification(method, params, events_tx)
    }
}

struct OpenCodeDialectPlugin;

impl AcpDialectPlugin for OpenCodeDialectPlugin {
    #[cfg(any(test, feature = "test-support"))]
    fn dialect(&self) -> AcpDialect {
        AcpDialect::OpenCode
    }

    fn initialize_meta(&self) -> Option<Map<String, Value>> {
        let mut meta = Map::new();
        meta.insert(
            "opencode/child-session-updates".to_string(),
            Value::Bool(true),
        );
        Some(meta)
    }

    fn handle_custom_notification(
        &self,
        method: &str,
        params: &Value,
        events_tx: &mpsc::UnboundedSender<ClientEvent>,
    ) -> bool {
        handle_child_update_notification(method, params, events_tx)
    }
}

fn handle_child_update_notification(
    method: &str,
    params: &Value,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
) -> bool {
    if !matches!(
        method,
        "opencode/session/child_update" | "session/child_update"
    ) {
        return false;
    }

    let inner_events = if params.get("update").is_some() {
        normalize_session_update_params(params)
    } else {
        Vec::new()
    };

    for event in normalize_opencode_child_update(params, inner_events) {
        let _ = events_tx.send(event);
    }

    true
}

type BrainSubagentFingerprint = (Option<SubagentStatus>, Option<u64>, Option<String>);

#[derive(Default)]
struct AntigravityDialectState {
    background_observer: AntigravityBackgroundTaskObserver,
    subagent_observer: AntigravitySubagentObserver,
    baseline_brain_subagents: HashSet<String>,
    last_brain_subagent_snapshots: HashMap<String, BrainSubagentFingerprint>,
    had_live_subagent_activity: bool,
    brain_scan_in_flight: bool,
    last_emitted_title: Option<String>,
    title_task: Option<JoinHandle<()>>,
}

struct BrainScanGuard {
    state: Arc<Mutex<AntigravityDialectState>>,
}

impl Drop for BrainScanGuard {
    fn drop(&mut self) {
        self.state.lock().brain_scan_in_flight = false;
    }
}

struct AntigravityDialectPlugin {
    roots: Arc<[PathBuf]>,
    state: Arc<Mutex<AntigravityDialectState>>,
}

impl AntigravityDialectPlugin {
    fn new(env_overrides: &BTreeMap<String, String>) -> Self {
        Self {
            roots: Arc::from(resolve_antigravity_roots(env_overrides)),
            state: Arc::new(Mutex::new(AntigravityDialectState::default())),
        }
    }

    async fn reconcile_background_work(
        &self,
        session_id: &str,
        events_tx: &mpsc::UnboundedSender<ClientEvent>,
    ) {
        let (check_subagents, check_bg_tasks) = {
            let state = self.state.lock();
            let check_subagents = state.had_live_subagent_activity;
            let check_bg_tasks = state.background_observer.has_active_tasks();

            if !check_subagents && !check_bg_tasks {
                return;
            }

            (check_subagents, check_bg_tasks)
        };

        let roots = self.roots.to_vec();
        let sid = session_id.to_string();

        let (discovered_subagents, session_notifications) = spawn_blocking(move || {
            let subagents = if check_subagents {
                discover_antigravity_brain_subagents(&roots, &sid)
            } else {
                Vec::new()
            };

            let notifications = if check_bg_tasks {
                read_antigravity_session_notification_texts(&roots, &sid)
            } else {
                Vec::new()
            };

            (subagents, notifications)
        })
        .await
        .unwrap_or_default();

        if check_subagents {
            emit_changed_brain_subagents(discovered_subagents, &self.state, events_tx);
        }

        if check_bg_tasks && !session_notifications.is_empty() {
            let mut settled_tasks = Vec::new();

            {
                let mut state = self.state.lock();
                for text in &session_notifications {
                    settled_tasks.extend(state.background_observer.observe_notification_text(text));
                }
            }

            for task in settled_tasks {
                let _ = events_tx.send(ClientEvent::BackgroundTaskUpserted(task));
            }
        }
    }

    async fn reconcile_session_title(
        &self,
        session_id: &str,
        events_tx: &mpsc::UnboundedSender<ClientEvent>,
    ) {
        if self.state.lock().last_emitted_title.is_some() {
            return;
        }

        let roots = self.roots.to_vec();
        let sid = session_id.to_string();

        let immediate = {
            let roots_clone = roots.clone();
            let sid_clone = sid.clone();
            spawn_blocking(move || read_antigravity_cached_session_title(&roots_clone, &sid_clone))
                .await
                .ok()
                .flatten()
        };

        if let Some(title) = immediate {
            emit_antigravity_fallback_title(&self.state, events_tx, title);
            return;
        }

        // Antigravity may persist generated titles to conversation_metadata.json slightly after
        // prompt completion; schedule a short bounded follow-up that yields to live ACP updates.
        let state = Arc::clone(&self.state);
        let tx = events_tx.clone();

        let task = tokio::spawn(async move {
            for delay_ms in ANTIGRAVITY_TITLE_POLL_DELAYS_MS {
                sleep(Duration::from_millis(*delay_ms)).await;

                if state.lock().last_emitted_title.is_some() {
                    return;
                }

                let roots_clone = roots.clone();
                let sid_clone = sid.clone();

                let found = spawn_blocking(move || {
                    read_antigravity_cached_session_title(&roots_clone, &sid_clone)
                })
                .await
                .ok()
                .flatten();

                if let Some(title) = found {
                    emit_antigravity_fallback_title(&state, &tx, title);
                    return;
                }
            }
        });

        if let Some(prev) = self.state.lock().title_task.replace(task) {
            prev.abort();
        }
    }
}

impl AcpDialectPlugin for AntigravityDialectPlugin {
    #[cfg(any(test, feature = "test-support"))]
    fn dialect(&self) -> AcpDialect {
        AcpDialect::Antigravity
    }

    fn provider_type(&self) -> ProviderType {
        ProviderType::Antigravity
    }

    fn reset_for_session(&self, session_id: &str, capture_baseline: bool) -> BoxFuture<'_, ()> {
        let session_id = session_id.to_string();

        Box::pin(async move {
            {
                let mut state = self.state.lock();
                state.last_brain_subagent_snapshots.clear();
                state.last_emitted_title = None;
                state.had_live_subagent_activity = false;

                if !capture_baseline {
                    state.baseline_brain_subagents.clear();
                }

                if let Some(task) = state.title_task.take() {
                    task.abort();
                }
            }

            if !capture_baseline {
                return;
            }

            let roots = self.roots.to_vec();

            let existing = spawn_blocking(move || {
                discover_antigravity_brain_subagent_ids(&roots, &session_id)
            })
            .await
            .unwrap_or_default();
            self.state.lock().baseline_brain_subagents = existing;
        })
    }

    fn on_replay_finished(&self) {
        let mut state = self.state.lock();
        state.background_observer.clear();
        state.subagent_observer.clear();
    }

    fn observe_session_update(
        &self,
        update: &Map<String, Value>,
        normalized: &[ClientEvent],
        replaying: bool,
    ) -> DialectUpdateOutcome {
        let mut state = self.state.lock();

        let (before, after) = state
            .background_observer
            .observe_session_update(update, normalized, replaying);
        let observed = state.subagent_observer.observe_session_update(update);

        for event in &observed.events {
            if let ClientEvent::SubagentUpserted(delta) = event {
                state
                    .baseline_brain_subagents
                    .remove(delta.subagent_id.as_str());
            }

            state.had_live_subagent_activity = true;
        }

        if observed.should_scan_brain {
            state.had_live_subagent_activity = true;
        }

        DialectUpdateOutcome {
            before,
            after,
            subagent_events: observed.events,
            should_scan_brain: observed.should_scan_brain,
        }
    }

    fn trigger_background_scan(
        &self,
        session_id: String,
        events_tx: mpsc::UnboundedSender<ClientEvent>,
    ) {
        {
            let mut state = self.state.lock();
            if state.brain_scan_in_flight {
                return;
            }
            state.brain_scan_in_flight = true;
        }

        let roots = Arc::clone(&self.roots);
        let state = Arc::clone(&self.state);

        tokio::spawn(async move {
            let _scan_guard = BrainScanGuard {
                state: Arc::clone(&state),
            };

            let discovered =
                spawn_blocking(move || discover_antigravity_brain_subagents(&roots, &session_id))
                    .await
                    .unwrap_or_default();

            drop(_scan_guard);

            emit_changed_brain_subagents(discovered, &state, &events_tx);
        });
    }

    fn on_live_title_emitted(&self, title: &str) {
        self.state.lock().last_emitted_title = Some(title.to_string());
    }

    fn on_prompt_finished<'a>(
        &'a self,
        session_id: &'a str,
        events_tx: &'a mpsc::UnboundedSender<ClientEvent>,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.reconcile_background_work(session_id, events_tx).await;
            self.reconcile_session_title(session_id, events_tx).await;
        })
    }

    fn poll_background_work<'a>(
        &'a self,
        session_id: &'a str,
        events_tx: &'a mpsc::UnboundedSender<ClientEvent>,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.reconcile_background_work(session_id, events_tx).await;
        })
    }

    fn load_subagent_history(
        &self,
        parent_session_id: String,
        subagent_id: SubagentId,
    ) -> BoxFuture<'_, Result<Option<LoadedSubagentHistory>, ChatError>> {
        let roots = self.roots.to_vec();

        Box::pin(async move {
            let loaded = spawn_blocking(move || {
                load_antigravity_subagent_history(&roots, &parent_session_id, &subagent_id)
            })
            .await
            .map_err(|err| {
                ChatError::internal(format!(
                    "Failed to load Antigravity subagent history: {err}"
                ))
            })?;

            Ok(loaded)
        })
    }

    fn close(&self) {
        let mut state = self.state.lock();
        state.background_observer.clear();
        state.subagent_observer.clear();
        state.last_brain_subagent_snapshots.clear();
        state.last_emitted_title = None;

        if let Some(task) = state.title_task.take() {
            task.abort();
        }
    }
}

fn emit_changed_brain_subagents(
    discovered: Vec<SubagentDelta>,
    state_lock: &Mutex<AntigravityDialectState>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
) {
    let mut to_emit = Vec::new();

    {
        let mut state = state_lock.lock();

        for delta in discovered {
            let id = delta.subagent_id.as_str();

            if state.baseline_brain_subagents.contains(id) {
                continue;
            }

            let fingerprint = (delta.status, delta.tokens, delta.last_message.clone());

            if state.last_brain_subagent_snapshots.get(id) == Some(&fingerprint) {
                continue;
            }

            state
                .last_brain_subagent_snapshots
                .insert(id.to_string(), fingerprint);
            to_emit.push(delta);
        }
    }

    for delta in to_emit {
        let _ = events_tx.send(ClientEvent::SubagentUpserted(delta));
    }
}

fn emit_antigravity_fallback_title(
    state_lock: &Mutex<AntigravityDialectState>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    title: String,
) {
    {
        let mut state = state_lock.lock();
        if state.last_emitted_title.is_some() {
            return;
        }
        state.last_emitted_title = Some(title.clone());
    }

    let _ = events_tx.send(ClientEvent::SessionInfoUpdated {
        title: Some(title),
        updated_at_ms: None,
    });
}
