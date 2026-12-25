mod antigravity;
mod scan_and_hydrate;
mod sync_and_reimport;

use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use nmd_base::id::{ProviderId, WorkspaceId};
use nmd_protocol::workspace::WorkspaceType;
use nmd_storage::provider::{
    AntigravityProviderOptions, ClaudeProviderOptions, CodexProviderOptions, ProviderConfig,
    ProviderOptions,
};
use nmd_storage::records::WorkspaceConfig;

pub(super) fn sample_workspace(root: &Path) -> WorkspaceConfig {
    WorkspaceConfig {
        id: WorkspaceId::from("ws-1"),
        name: "Demo".to_string(),
        root_path: root.to_string_lossy().to_string(),
        additional_dirs: Vec::new(),
        trust_policy: None,
        default_provider_id: None,
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        temporary: false,
        pinned: false,
        created_at_ms: 1_000,
        updated_at_ms: 1_000,
    }
}

pub(super) fn claude_provider(id: &str, config_dir: &Path) -> ProviderConfig {
    ProviderConfig {
        id: ProviderId::from(id),
        name: "Claude".to_string(),
        icon: "claude".to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: true,
        options: ProviderOptions::Claude(ClaudeProviderOptions {
            binary_path: String::new(),
            config_dir: config_dir.to_string_lossy().to_string(),
            allow_bypass_permissions: true,
            extra_args: Vec::new(),
            debug_log: false,
            custom_api: None,
        }),
        env: Vec::new(),
        models: None,
        prompt_cache_ttl: None,
        sort_order: 0,
    }
}

pub(super) fn codex_provider(id: &str, home_path: &Path) -> ProviderConfig {
    ProviderConfig {
        id: ProviderId::from(id),
        name: "Codex".to_string(),
        icon: "codex".to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: true,
        options: ProviderOptions::Codex(CodexProviderOptions {
            binary_path: String::new(),
            home_path: home_path.to_string_lossy().to_string(),
            allow_bypass_permissions: true,
            extra_args: Vec::new(),
            debug_log: false,
            custom_api: None,
        }),
        env: Vec::new(),
        models: None,
        prompt_cache_ttl: None,
        sort_order: 1,
    }
}

pub(super) fn antigravity_provider(id: &str) -> ProviderConfig {
    ProviderConfig {
        id: ProviderId::from(id),
        name: "Antigravity".to_string(),
        icon: "antigravity".to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: true,
        options: ProviderOptions::Antigravity(AntigravityProviderOptions {
            binary_path: String::new(),
            allow_bypass_permissions: true,
            auto_allow_mcp_in_auto_mode: false,
            extra_args: Vec::new(),
            debug_log: false,
            custom_api: None,
        }),
        env: Vec::new(),
        models: None,
        prompt_cache_ttl: None,
        sort_order: 2,
    }
}

pub(super) fn tiny_png_base64() -> String {
    // Minimal 1x1 PNG header + payload sufficient for image header sniffing.
    let bytes: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D',
        b'R',
    ];
    STANDARD.encode(bytes)
}
