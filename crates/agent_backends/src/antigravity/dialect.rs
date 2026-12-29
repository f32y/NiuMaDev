//! Antigravity specialization of [`AcpDialectPlugin`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gpui_tokio::spawn_blocking;
use nmd_agent_core::agent_client::{
    BoxFuture, ClientEvent, ClientSessionPolicy, LoadedSubagentHistory, SubagentDelta,
    TranscriptEvent,
};
use nmd_agent_core::error::ChatError;
use nmd_agent_core::title_coordinator::TitleGenerationCoordinator;
use nmd_base::id::SubagentId;
use nmd_protocol::chat::SubagentStatus;
use parking_lot::Mutex;
use serde_json::{Map, Value};
use tokio::sync::mpsc;
use tokio::time::sleep;

#[cfg(any(test, feature = "test-support"))]
use crate::acp::dialect::AcpDialect;
use crate::antigravity::background_tasks::{
    AntigravityBackgroundTaskObserver, read_antigravity_session_notification_texts,
};
use crate::antigravity::descriptor::antigravity_capabilities;
use crate::antigravity::subagent_loader::{
    AntigravitySubagentObserver, discover_antigravity_brain_subagent_ids,
    discover_antigravity_brain_subagents, load_antigravity_subagent_history,
    read_antigravity_cached_session_title, resolve_antigravity_roots,
};
use crate::shared::acp_transport::{AcpDialectHook, AcpHookUpdateOutcome};

const ANTIGRAVITY_TITLE_POLL_DELAYS_MS: &[u64] = &[2_000, 3_000];

type BrainSubagentFingerprint = (Option<SubagentStatus>, Option<u64>, Option<String>);

#[derive(Default)]
struct AntigravityDialectState {
    background_observer: AntigravityBackgroundTaskObserver,
    subagent_observer: AntigravitySubagentObserver,
    baseline_brain_subagents: HashSet<String>,
    last_brain_subagent_snapshots: HashMap<String, BrainSubagentFingerprint>,
    had_live_subagent_activity: bool,
    brain_scan_in_flight: bool,
    title_coordinator: TitleGenerationCoordinator,
}

struct BrainScanGuard {
    state: Arc<Mutex<AntigravityDialectState>>,
}

impl Drop for BrainScanGuard {
    fn drop(&mut self) {
        self.state.lock().brain_scan_in_flight = false;
    }
}

pub(crate) struct AntigravityDialectPlugin {
    roots: Arc<[PathBuf]>,
    session_policy: ClientSessionPolicy,
    state: Arc<Mutex<AntigravityDialectState>>,
}

impl AntigravityDialectPlugin {
    pub(crate) fn new(
        env_overrides: &BTreeMap<String, String>,
        session_policy: Option<ClientSessionPolicy>,
    ) -> Self {
        Self {
            roots: Arc::from(resolve_antigravity_roots(env_overrides)),
            session_policy: session_policy
                .unwrap_or_else(|| antigravity_capabilities().default_session_policy),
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

        let roots = Arc::clone(&self.roots);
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
        let Some(mut ticket) = self
            .state
            .lock()
            .title_coordinator
            .begin_replacing_untitled()
        else {
            return;
        };

        let roots = Arc::clone(&self.roots);
        let sid = session_id.to_string();

        if let Some(title) = fetch_cached_title(Arc::clone(&roots), sid.clone()).await {
            emit_antigravity_fallback_title(&self.state, events_tx, ticket.epoch, title);
            return;
        }

        if !self.state.lock().title_coordinator.is_current(ticket.epoch) {
            return;
        }

        // Antigravity may persist generated titles to conversation_metadata.json slightly after
        // prompt completion; schedule a short bounded follow-up that yields to live ACP updates.
        let state = Arc::clone(&self.state);
        let tx = events_tx.clone();
        let epoch = ticket.epoch;

        let task = tokio::spawn(async move {
            for delay_ms in ANTIGRAVITY_TITLE_POLL_DELAYS_MS {
                tokio::select! {
                    _ = &mut ticket.cancel_rx => return,
                    _ = sleep(Duration::from_millis(*delay_ms)) => {}
                }

                if !state.lock().title_coordinator.is_current(epoch) {
                    return;
                }

                if let Some(title) = fetch_cached_title(Arc::clone(&roots), sid.clone()).await {
                    emit_antigravity_fallback_title(&state, &tx, epoch, title);
                    return;
                }
            }

            let _ = state.lock().title_coordinator.finish(epoch);
        });

        self.state.lock().title_coordinator.attach_task(epoch, task);
    }
}

impl AcpDialectHook for AntigravityDialectPlugin {
    #[cfg(any(test, feature = "test-support"))]
    fn dialect(&self) -> AcpDialect {
        AcpDialect::Antigravity
    }

    fn session_policy(&self) -> ClientSessionPolicy {
        self.session_policy
    }

    fn reset_for_session(&self, session_id: &str, capture_baseline: bool) -> BoxFuture<'_, ()> {
        let session_id = session_id.to_string();

        Box::pin(async move {
            {
                let mut state = self.state.lock();
                state.last_brain_subagent_snapshots.clear();
                state.title_coordinator.reset_session();
                state.had_live_subagent_activity = false;

                if !capture_baseline {
                    state.baseline_brain_subagents.clear();
                }
            }

            if !capture_baseline {
                return;
            }

            let roots = Arc::clone(&self.roots);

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
        normalized: &mut Vec<ClientEvent>,
        replaying: bool,
    ) -> AcpHookUpdateOutcome {
        let mut state = self.state.lock();

        let observed = state.subagent_observer.observe_session_update(update);

        if observed.suppress_tool_call {
            normalized.retain(|event| {
                !matches!(
                    event,
                    ClientEvent::Transcript {
                        event: TranscriptEvent::ToolCallStarted { .. }
                            | TranscriptEvent::ToolCallUpdated(_),
                        ..
                    }
                )
            });
        }

        let (before, mut after) = state
            .background_observer
            .observe_session_update(update, normalized, replaying);

        if !replaying {
            for event in normalized.iter() {
                let focus = match event {
                    ClientEvent::Transcript {
                        event: TranscriptEvent::ToolCallStarted { normalized, .. },
                        ..
                    } => normalized.focus_label.clone(),
                    ClientEvent::Transcript {
                        event: TranscriptEvent::ToolCallUpdated(data),
                        ..
                    } => data.focus_label.clone(),
                    _ => None,
                };

                if let Some(label) = focus {
                    after.push(ClientEvent::TurnFocusUpdated { label: Some(label) });
                }
            }
        }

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

        AcpHookUpdateOutcome {
            before,
            after,
            subagent_events: observed.events,
            should_trigger_background_scan: observed.should_scan_brain,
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

    fn on_live_title_emitted(&self, _title: &str) {
        self.state.lock().title_coordinator.mark_title_emitted();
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
        let roots = Arc::clone(&self.roots);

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
        state.title_coordinator.close();
    }
}

async fn fetch_cached_title(roots: Arc<[PathBuf]>, sid: String) -> Option<String> {
    spawn_blocking(move || read_antigravity_cached_session_title(&roots, &sid))
        .await
        .ok()
        .flatten()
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
    epoch: u64,
    title: String,
) {
    if !state_lock
        .lock()
        .title_coordinator
        .try_claim_title_emission(epoch)
    {
        return;
    }

    let _ = events_tx.send(ClientEvent::SessionInfoUpdated {
        title: Some(title),
        updated_at_ms: None,
    });
}
