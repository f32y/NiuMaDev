use std::collections::BTreeMap;
use std::sync::Arc;

use nmd_base::error::DomainErrorCode;
use nmd_base::id::{ExternalChatId, ProviderId};
use nmd_chat::active_chat::ActiveChat;
use nmd_chat::agent_client::{
    AgentClient, ListedExternalChat, OpenSessionMode, OpenSessionRequest, QuestionDecision,
    SharedAgentClient, UrlDecision,
};
use nmd_chat::error::ChatError;
use nmd_chat::runtime::ChatRuntime;
use nmd_protocol::chat::{
    ChatPhase, ChatSnapshot, PermissionPrompt, QuestionPrompt, QueuePauseReason, ToolCallStatus,
    TranscriptItem, TurnOutcome,
};
use nmd_storage::provider::ProviderConfig;
use serde_json::Value;

use super::{
    BackendTestHarness, assistant_text, config_value, has_config_value, has_turn_outcome,
    select_permission, snapshot, submit_text, thought_text, wait_for_assistant_contains,
    wait_for_slot, wait_for_turn_count, wait_until_phase,
};

pub trait PooledBackend {
    fn spawn_count(&self) -> usize;

    fn pool_size(&self) -> usize;

    fn is_server_running(&self, provider_id: &ProviderId) -> bool;

    fn open_probe_client(&self, provider_id: &ProviderId) -> SharedAgentClient;
}

pub struct InteractiveConformanceSpec<'a> {
    pub chat_title: Option<&'a str>,
    pub prompt: &'a str,
    pub permissions: &'a [&'a str],
    pub check_permission: Option<fn(&PermissionPrompt, ChatPhase)>,
    pub question_answer: (&'a str, Value),
    pub check_question: Option<fn(&QuestionPrompt)>,
    pub url_host: Option<Option<&'static str>>,
    pub slow_prompt: &'a str,
    pub slow_needle: &'a str,
    pub queued_prompt: &'a str,
    pub cancel_expected_turns: usize,
    pub auth_prompt: &'a str,
    pub auth_expected_turns: Option<usize>,
}

pub type ConfigEntry<'a> = (&'a str, &'a str);

pub type RejectedConfig<'a> = (&'a str, &'a str, Option<DomainErrorCode>);

#[derive(Default)]
pub struct ConfigRollbackSpec<'a> {
    pub mode: Option<&'a str>,
    pub ordered_options: &'a [ConfigEntry<'a>],
    pub concurrent_pair: Option<[ConfigEntry<'a>; 2]>,
    pub concurrent_rejected: Option<RejectedConfig<'a>>,
    pub sequential_rejected: Option<RejectedConfig<'a>>,
    pub expected_values: &'a [ConfigEntry<'a>],
}

pub struct PooledMultiplexSpec<'a> {
    pub titles: [&'a str; 3],
    pub expected_model: &'a str,
    pub expected_thought_level: &'a str,
    pub expected_assistant_a: &'a str,
    pub expected_thought_a: &'a str,
    pub shell_tool_name: &'a str,
    pub shell_output_needle: Option<&'a str>,
    pub diff_tool_name: &'a str,
    pub expected_diff_count: usize,
    pub expected_usage: (u64, u64),
    pub leaked_needle_for_b: &'a str,
}

/// Hibernates a live chat, checks eviction and SQLite state, runs an optional post-hibernate
/// hook, resumes the chat, and verifies transcript preservation and cleared hibernation state.
pub async fn assert_hibernate_and_resume<S>(
    harness: &BackendTestHarness<S>,
    chat: &Arc<ActiveChat>,
    allow_html_file_read: bool,
    after_hibernate: impl AsyncFnOnce(),
) -> Arc<ActiveChat> {
    let chat_id = chat.chat_id();
    let expected_items = snapshot(chat).await.items.len();

    harness.runtime.hibernate_chat(&chat_id).await;
    assert_eq!(chat.phase(), ChatPhase::Idle);
    assert!(!chat.is_live());
    assert!(harness.runtime.get_active_chat(&chat_id).is_none());
    assert!(harness.get_chat(&chat_id).await.hibernated);

    after_hibernate().await;

    let resumed = harness
        .resume_chat(chat_id.clone(), allow_html_file_read)
        .await;
    assert!(resumed.is_live());
    wait_until_phase(&resumed, ChatPhase::Ready).await;
    assert_eq!(snapshot(&resumed).await.items.len(), expected_items);
    assert!(!harness.get_chat(&chat_id).await.hibernated);

    resumed
}

/// Runs a slow turn, enqueues a follow-up while streaming, cancels the active turn, and verifies
/// that the queue pauses with `QueuePauseReason::Cancelled` and records `TurnOutcome::Cancelled`.
pub async fn assert_slow_cancel_pauses_queue(
    runtime: &ChatRuntime,
    chat: &Arc<ActiveChat>,
    slow_prompt: &str,
    stream_needle: &str,
    queued_prompt: &str,
    expected_turns: usize,
) -> ChatSnapshot {
    let chat_id = chat.chat_id();
    submit_text(runtime, &chat_id, slow_prompt).await;
    wait_for_assistant_contains(chat, stream_needle).await;
    submit_text(runtime, &chat_id, queued_prompt).await;

    assert_eq!(
        snapshot(chat)
            .await
            .slots
            .queued_prompts
            .as_ref()
            .map(Vec::len),
        Some(1)
    );

    runtime.cancel_turn(&chat_id).await.expect("cancel turn");
    wait_for_turn_count(chat, expected_turns).await;
    wait_until_phase(chat, ChatPhase::Ready).await;

    let snap = snapshot(chat).await;
    assert_eq!(snap.slots.queued_prompts.as_ref().map(Vec::len), Some(1));
    assert_eq!(
        snap.slots.queue_paused_reason,
        Some(QueuePauseReason::Cancelled)
    );
    assert!(has_turn_outcome(&snap, TurnOutcome::Cancelled));

    snap
}

/// Verifies interactive permissions, questions, optional URL elicitation, slow-turn cancellation
/// with queue pause, and auth-error transitions across every driver backend.
pub async fn assert_interactive_cancel_and_auth_conformance<S>(
    harness: &BackendTestHarness<S>,
    spec: InteractiveConformanceSpec<'_>,
    after_interactive: impl AsyncFnOnce(&Arc<ActiveChat>, ChatSnapshot),
    after_cancel: impl FnOnce(ChatSnapshot),
) {
    let chat = harness.create_chat(spec.chat_title, false).await;
    let chat_id = chat.chat_id();
    harness.submit(&chat_id, spec.prompt).await;

    let mut previous_perm_id: Option<String> = None;

    for (idx, option_id) in spec.permissions.iter().enumerate() {
        let perm_id = wait_for_slot(&chat, "permission prompt", |slots| {
            let perm = slots.pending_permissions.first()?;

            if previous_perm_id.as_deref() == Some(perm.permission_request_id.as_str()) {
                return None;
            }

            if idx == 0
                && let Some(check) = spec.check_permission
            {
                check(perm, slots.phase);
            }

            Some(perm.permission_request_id.clone())
        })
        .await;

        harness
            .runtime
            .respond_permission(&chat_id, &perm_id, select_permission(option_id))
            .await
            .expect("respond permission");

        previous_perm_id = Some(perm_id);
    }

    let question_id = wait_for_slot(&chat, "question prompt", |slots| {
        let prompt = slots.pending_questions.as_ref()?.first()?;
        if let Some(check) = spec.check_question {
            check(prompt);
        }
        Some(prompt.question_request_id.clone())
    })
    .await;

    let (q_key, q_val) = spec.question_answer;
    let answers = BTreeMap::from([(q_key.to_string(), q_val)]);

    harness
        .runtime
        .respond_question(
            &chat_id,
            &question_id,
            QuestionDecision::Accepted { answers },
        )
        .await
        .expect("respond question");

    if let Some(expected_host) = spec.url_host {
        let url_id = wait_for_slot(&chat, "URL elicitation", |slots| {
            let prompt = slots.pending_url_elicitations.as_ref()?.first()?;
            if let Some(host) = expected_host {
                assert_eq!(prompt.display_host, host);
            }
            Some(prompt.elicitation_request_id.clone())
        })
        .await;

        harness
            .runtime
            .respond_url(&chat_id, &url_id, UrlDecision::Accepted)
            .await
            .expect("respond url");
    }

    wait_for_turn_count(&chat, 1).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    let snap_interactive = snapshot(&chat).await;
    after_interactive(&chat, snap_interactive).await;

    let snap_cancel = assert_slow_cancel_pauses_queue(
        &harness.runtime,
        &chat,
        spec.slow_prompt,
        spec.slow_needle,
        spec.queued_prompt,
        spec.cancel_expected_turns,
    )
    .await;
    after_cancel(snap_cancel);

    harness.submit(&chat_id, spec.auth_prompt).await;

    if let Some(turns) = spec.auth_expected_turns {
        wait_for_turn_count(&chat, turns).await;
    }

    wait_until_phase(&chat, ChatPhase::AuthRequired).await;
}

fn assert_rejected_config(res: Result<(), ChatError>, expected_code: Option<DomainErrorCode>) {
    let err = res.expect_err("rejected config option must fail");
    if let Some(code) = expected_code {
        assert_eq!(err.code(), code);
    }
}

/// Verifies ordered and concurrent config mutations and rejected-option rollback safety.
pub async fn assert_config_mutations_and_rollback_conformance(
    runtime: &ChatRuntime,
    chat: &Arc<ActiveChat>,
    spec: ConfigRollbackSpec<'_>,
    prepare_sequential_reject: impl FnOnce(),
) {
    let chat_id = chat.chat_id();
    let set = |id: &str, val: &str| runtime.set_config_option(&chat_id, id.into(), val.into());

    if let Some(mode) = spec.mode {
        runtime
            .set_mode(&chat_id, mode.into())
            .await
            .expect("set_mode");
    }

    for &(id, value) in spec.ordered_options {
        set(id, value).await.expect("set_config_option");
    }

    if let Some([(k1, v1), (k2, v2)]) = spec.concurrent_pair {
        if let Some((rk, rv, code)) = spec.concurrent_rejected {
            let (r1, rej_res, r2) = tokio::join!(set(k1, v1), set(rk, rv), set(k2, v2));
            r1.expect("first concurrent config option");
            assert_rejected_config(rej_res, code);
            r2.expect("second concurrent config option");
        } else {
            let (r1, r2) = tokio::join!(set(k1, v1), set(k2, v2));
            r1.expect("first concurrent config option");
            r2.expect("second concurrent config option");
        }
    }

    prepare_sequential_reject();

    if let Some((rk, rv, code)) = spec.sequential_rejected {
        assert_rejected_config(set(rk, rv).await, code);
    }

    if !spec.expected_values.is_empty() {
        let snap = snapshot(chat).await;
        for &(id, value) in spec.expected_values {
            assert_eq!(config_value(&snap.slots.config_options, id), Some(value));
        }
    }
}

/// Verifies pooled cold-start deduplication, concurrent stream isolation, rich turn artifacts,
/// chat listing, fork, and hibernate/resume on a shared pooled backend.
pub async fn assert_pooled_multiplex_and_isolation_conformance<S: PooledBackend>(
    harness: &BackendTestHarness<S>,
    spec: PooledMultiplexSpec<'_>,
    check_initial: impl FnOnce(&ChatSnapshot),
    check_rich_turn: impl FnOnce(&ChatSnapshot),
    check_listed: impl FnOnce(&[ListedExternalChat]),
) {
    let (chat_a, chat_b, chat_c) = tokio::join!(
        harness.create_chat(Some(spec.titles[0]), false),
        harness.create_chat(Some(spec.titles[1]), false),
        harness.create_chat(Some(spec.titles[2]), false),
    );

    assert_eq!(harness.state.spawn_count(), 1);
    assert_eq!(harness.state.pool_size(), 1);

    let snap_a = snapshot(&chat_a).await;
    assert!(config_value(&snap_a.slots.config_options, "mode").is_some());
    assert!(has_config_value(
        &snap_a.slots.config_options,
        "model",
        spec.expected_model
    ));
    assert!(has_config_value(
        &snap_a.slots.config_options,
        "thought_level",
        spec.expected_thought_level
    ));

    check_initial(&snap_a);

    harness.submit(&chat_a.chat_id(), "run_full_turn").await;
    harness.submit(&chat_b.chat_id(), "only_for_b").await;

    for chat in [&chat_a, &chat_b] {
        wait_for_turn_count(chat, 1).await;
        wait_until_phase(chat, ChatPhase::Ready).await;
    }

    let (final_a, final_b) = (snapshot(&chat_a).await, snapshot(&chat_b).await);

    assert_eq!(assistant_text(&final_a), spec.expected_assistant_a);
    assert_eq!(thought_text(&final_a), spec.expected_thought_a);
    assert!(final_a.items.iter().any(|item| matches!(
        item,
        TranscriptItem::ToolCall(tc)
            if tc.name == spec.shell_tool_name
                && tc.status == ToolCallStatus::Completed
                && tc.exit_code == Some(0)
                && spec.shell_output_needle.is_none_or(|n| {
                    tc.output_text.as_deref().is_some_and(|out| out.contains(n))
                })
    )));
    assert!(final_a.items.iter().any(|item| matches!(
        item,
        TranscriptItem::ToolCall(tc)
            if tc.name == spec.diff_tool_name
                && tc.diffs.as_ref().is_some_and(|diffs| {
                    diffs.len() == spec.expected_diff_count
                        && diffs[0].old_text.is_none()
                        && diffs[0].new_text.is_empty()
                        && diffs[0]
                            .precomputed
                            .as_ref()
                            .is_some_and(|pre| pre.added == 1 && pre.deleted == 1)
                })
    )));
    assert_eq!(final_a.slots.plan.len(), 2);
    assert_eq!(
        final_a
            .slots
            .usage
            .map(|u| (u.used_tokens, u.window_tokens)),
        Some(spec.expected_usage)
    );

    check_rich_turn(&final_a);

    let assistant_b = assistant_text(&final_b);
    assert!(assistant_b.contains("only_for_b"));
    assert!(!assistant_b.contains(spec.leaked_needle_for_b));
    assert!(final_b.slots.plan.is_empty());

    let probe = harness.state.open_probe_client(&harness.provider.id);
    probe.initialize().await.expect("probe init");
    let listed = probe
        .list_chats(Some(harness.cwd()))
        .await
        .expect("list chats");
    assert_eq!(listed.len(), 3);
    check_listed(&listed);
    probe.close().await;

    let forked = harness.fork_chat(chat_a.chat_id(), None, false).await;
    assert_ne!(forked.chat_id(), chat_a.chat_id());

    let resumed = assert_hibernate_and_resume(harness, &chat_c, false, async || {}).await;
    assert_eq!(resumed.chat_id(), chat_c.chat_id());
    assert_eq!(harness.state.spawn_count(), 1);
}

/// Seeds two distinct providers on a pooled runtime and verifies separate pool entries and spawns.
pub async fn assert_two_provider_pool_isolation<S: PooledBackend>(
    harness: &BackendTestHarness<S>,
    provider_a: ProviderConfig,
    provider_b: ProviderConfig,
    title_a: &str,
    title_b: &str,
) -> (Arc<ActiveChat>, Arc<ActiveChat>) {
    harness
        .runtime
        .upsert_provider(&provider_a)
        .await
        .expect("seed provider A");

    harness
        .runtime
        .upsert_provider(&provider_b)
        .await
        .expect("seed provider B");

    let chat_a = harness
        .create_chat_with_provider(provider_a, Some(title_a), false)
        .await;
    let chat_b = harness
        .create_chat_with_provider(provider_b, Some(title_b), false)
        .await;

    assert_eq!(harness.state.pool_size(), 2);
    assert_eq!(harness.state.spawn_count(), 2);
    assert_ne!(chat_a.chat_id(), chat_b.chat_id());

    (chat_a, chat_b)
}

/// Verifies resuming a missing external session returns `DomainErrorCode::NotFound`.
pub async fn assert_missing_resume_not_found(
    client: &dyn AgentClient,
    cwd: String,
    missing_id: &str,
) {
    let err = client
        .open_session(OpenSessionRequest::with_mode(
            OpenSessionMode::Resume(ExternalChatId::from(missing_id)),
            cwd,
            Vec::new(),
            Vec::new(),
        ))
        .await
        .expect_err("missing session should return not found");
    assert_eq!(err.code(), DomainErrorCode::NotFound);
}
