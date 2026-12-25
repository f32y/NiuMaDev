use std::sync::Arc;

use nmd_base::id::{ProviderId, WorkspaceId};
use nmd_chat::runtime::{ChatRuntime, CreateChatRequest, ResumeChatRequest};
use nmd_chat::test_support::{ScriptedAgentClient, ScriptedAgentFactoryExt, TurnScript};
use nmd_protocol::chat::{ChatPhase, TranscriptItem, TurnOutcome};
use nmd_storage::provider::{ClaudeProviderOptions, ProviderConfig, ProviderOptions};

use super::{start_runtime_env, wait_for_turn_count, wait_until_phase};

/// Exercises the core session lifecycle (create, prompt, hibernate, resume, follow-up turn, close)
/// uniformly across every `AgentClient` driver harness.
pub async fn assert_driver_lifecycle_conformance(
    runtime: &Arc<ChatRuntime>,
    workspace_id: WorkspaceId,
    provider: ProviderConfig,
    cwd: String,
    driver_label: &str,
) {
    let first_prompt = format!("conformance-turn-1-{driver_label}");
    let second_prompt = format!("conformance-turn-2-{driver_label}");

    let chat = runtime
        .create_chat(CreateChatRequest {
            workspace_id,
            provider: provider.clone(),
            cwd,
            title: Some(format!("Conformance {driver_label}")),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .unwrap_or_else(|err| panic!("{driver_label}: create_chat failed: {err}"));

    assert!(chat.is_live(), "{driver_label}: new chat should be live");
    assert_eq!(chat.phase(), ChatPhase::Ready);

    chat.submit_prompt(first_prompt.clone(), Vec::new(), Vec::new())
        .unwrap_or_else(|err| panic!("{driver_label}: submit turn 1 failed: {err}"));
    wait_for_turn_count(&chat, 1).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    let (snap1, _) = chat.attach(None);

    assert!(
        snap1.items.iter().any(|item| matches!(
            item,
            TranscriptItem::AssistantMessage(msg) if msg.text.contains(&first_prompt)
        )),
        "{driver_label}: assistant reply should contain turn 1 prompt"
    );
    assert!(
        snap1.items.iter().any(|item| matches!(
            item,
            TranscriptItem::TurnStatus(status)
                if status.turn == 1 && status.status == TurnOutcome::Completed
        )),
        "{driver_label}: turn 1 should complete cleanly"
    );

    let chat_id = chat.chat_id().clone();
    runtime.hibernate_chat(&chat_id).await;
    assert!(
        !chat.is_live(),
        "{driver_label}: hibernated chat should drop live client"
    );

    let resumed = runtime
        .resume_chat(ResumeChatRequest {
            chat_id: chat_id.clone(),
            provider,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_context: None,
        })
        .await
        .unwrap_or_else(|err| panic!("{driver_label}: resume_chat failed: {err}"));

    assert!(
        resumed.is_live(),
        "{driver_label}: resumed chat should be live"
    );
    wait_until_phase(&resumed, ChatPhase::Ready).await;

    let (snap_resumed, _) = resumed.attach(None);

    assert!(
        snap_resumed.items.iter().any(|item| matches!(
            item,
            TranscriptItem::UserMessage(msg) if msg.text == first_prompt
        )),
        "{driver_label}: resumed transcript should preserve turn 1 prompt"
    );

    resumed
        .submit_prompt(second_prompt.clone(), Vec::new(), Vec::new())
        .unwrap_or_else(|err| panic!("{driver_label}: submit turn 2 failed: {err}"));
    wait_for_turn_count(&resumed, 2).await;
    wait_until_phase(&resumed, ChatPhase::Ready).await;

    let (snap2, _) = resumed.attach(None);

    assert!(
        snap2.items.iter().any(|item| matches!(
            item,
            TranscriptItem::AssistantMessage(msg) if msg.text.contains(&second_prompt)
        )),
        "{driver_label}: turn 2 reply should contain turn 2 prompt"
    );

    runtime.close_chat(&chat_id).await;
    assert!(
        !resumed.is_live(),
        "{driver_label}: closed chat must not stay live"
    );
}

#[tokio::test]
async fn scripted_agent_lifecycle_conformance() {
    let (factory, _handle) = ScriptedAgentClient::builder()
        .default_turn(|sub| TurnScript::Reply(format!("echo:{}", sub.text)))
        .build_factory();

    let provider = ProviderConfig {
        id: ProviderId::from("scripted"),
        name: "Scripted".to_string(),
        icon: "claude".to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: false,
        options: ProviderOptions::Claude(ClaudeProviderOptions::default()),
        env: Vec::new(),
        models: None,
        prompt_cache_ttl: None,
        sort_order: 0,
    };

    let env = start_runtime_env(
        "ws-conformance-scripted",
        "Scripted Conformance",
        None,
        Some(&provider),
        factory,
        0,
    )
    .await;

    assert_driver_lifecycle_conformance(
        &env.runtime,
        env.workspace_id,
        provider,
        env.workspace_dir.to_string_lossy().to_string(),
        "scripted",
    )
    .await;

    env.runtime.shutdown().await;
}
