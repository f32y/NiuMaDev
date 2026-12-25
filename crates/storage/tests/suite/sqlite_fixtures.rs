use std::collections::BTreeMap;

use nmd_base::id::{ChatId, ExternalChatId, ProviderId, WorkspaceId};
use nmd_protocol::chat::{
    ChatBackendMeta, ContextUsage, PlanStep, PlanStepPriority, PlanStepStatus,
};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::trust::WorkspaceTrustPolicy;
use nmd_protocol::workspace::{ChatLifecycle, ChatType, WorkspaceType};
use nmd_storage::provider::{
    ClaudeProviderOptions, ModelThoughtLevelSpec, ModelThoughtLevelsPolicy, PromptCacheTtl,
    ProviderConfig, ProviderModelSettings, ProviderOptions, ThoughtLevelOption,
};
use nmd_storage::records::{ChatRecord, WorkspaceConfig};

pub(super) fn make_claude_provider(id: &str) -> ProviderConfig {
    let mut model_thought_specs = BTreeMap::new();

    model_thought_specs.insert(
        "claude-opus-4-6".to_string(),
        ModelThoughtLevelSpec {
            supported: ModelThoughtLevelsPolicy::Custom {
                levels: vec![
                    ThoughtLevelOption {
                        value: "low".to_string(),
                        label: None,
                        description: None,
                    },
                    ThoughtLevelOption {
                        value: "xhigh".to_string(),
                        label: Some("Extra High".to_string()),
                        description: None,
                    },
                ],
            },
            default_level: Some("xhigh".to_string()),
        },
    );

    ProviderConfig {
        id: ProviderId::from(id),
        name: "Claude Custom".to_string(),
        icon: "claude".to_string(),
        accent_color: Some("#d97757".to_string()),
        enabled: true,
        is_builtin: false,
        options: ProviderOptions::Claude(ClaudeProviderOptions {
            binary_path: String::new(),
            config_dir: String::new(),
            allow_bypass_permissions: true,
            extra_args: vec![],
            debug_log: false,
            custom_api: None,
        }),
        env: vec![],
        models: Some(ProviderModelSettings {
            default_model: Some("claude-opus-4-6".to_string()),
            default_thought_level: Some("high".to_string()),
            model_thought_specs,
            ..ProviderModelSettings::default()
        }),
        prompt_cache_ttl: Some(PromptCacheTtl::FiveMinutes),
        sort_order: 1,
    }
}

pub(super) fn make_workspace(
    id: &str,
    path: &str,
    default_provider: Option<&str>,
) -> WorkspaceConfig {
    WorkspaceConfig {
        id: WorkspaceId::from(id),
        name: "Repo".to_string(),
        root_path: path.to_string(),
        additional_dirs: vec!["/extra/dir".to_string()],
        trust_policy: Some(WorkspaceTrustPolicy::PreTrust),
        default_provider_id: default_provider.map(ProviderId::from),
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        temporary: false,
        pinned: false,
        created_at_ms: 100,
        updated_at_ms: 200,
    }
}

pub(super) fn make_chat(id: &str, ws_id: &str, provider_id: Option<&str>) -> ChatRecord {
    ChatRecord {
        chat_id: ChatId::from(id),
        workspace_id: WorkspaceId::from(ws_id),
        provider_id: provider_id.map(ProviderId::from),
        provider_type: ProviderType::Claude,
        external_chat_id: ExternalChatId::from(format!("ext-{id}")),
        cwd: "/repo".to_string(),
        title: "Test chat".to_string(),
        custom_title: None,
        lifecycle: ChatLifecycle::Open,
        hibernated: false,
        pinned: false,
        chat_type: ChatType::Main,
        parent_chat_id: None,
        forked_from_turn: None,
        forked_from_item_id: None,
        pending_handoff_text: None,
        tab_order: 0,
        last_mode_id: None,
        last_model_id: Some("claude-opus-4-6".to_string()),
        last_thought_level: Some("xhigh".to_string()),
        usage: Some(ContextUsage::new(1500, 200_000)),
        plan: vec![PlanStep {
            content: "Audit schema".to_string(),
            status: PlanStepStatus::Completed,
            priority: Some(PlanStepPriority::High),
        }],
        backend_meta: ChatBackendMeta::default(),
        created_at_ms: 100,
        updated_at_ms: 200,
        last_activity_at_ms: Some(200),
        archived_at_ms: None,
    }
}
