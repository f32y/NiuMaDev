//! Built-in [`HarnessRegistry`] assembly with the sole exhaustive [`HarnessType`] instantiation match.

use std::sync::{Arc, Once};

use nmd_agent_core::harness::{Harness, HarnessRegistry, HarnessRegistryInit};
use nmd_platform::login_env::LoginShellEnv;
use nmd_protocol::provider::HarnessType;

use crate::acp::AcpHarness;
use crate::antigravity::AntigravityHarness;
use crate::claude::ClaudeHarness;
use crate::codex::CodexHarness;
#[cfg(any(test, feature = "test-support"))]
use crate::codex::{CodexProcessPool, CodexServerConnector};
use crate::dsh::DshHarness;
#[cfg(any(test, feature = "test-support"))]
use crate::dsh::{DshProcessPool, DshServerConnector};

fn register_builtin_fallback_paths(registry: &Arc<HarnessRegistry>) {
    static FALLBACK_PATHS_ONCE: Once = Once::new();

    FALLBACK_PATHS_ONCE.call_once(|| {
        let reg = Arc::clone(registry);
        LoginShellEnv::set_extra_fallback_path_provider(Some(Arc::new(move |home, platform| {
            reg.collect_extra_path_search_dirs(home, platform)
        })));
    });
}

/// Builds the production [`HarnessRegistry`] registering every built-in harness backend.
pub fn builtin_registry(init: HarnessRegistryInit) -> Arc<HarnessRegistry> {
    let harnesses = HarnessType::ALL
        .iter()
        .copied()
        .map(|ty| instantiate_builtin(ty, &init))
        .collect();

    let registry = Arc::new(HarnessRegistry::from_harnesses(harnesses));
    register_builtin_fallback_paths(&registry);

    registry
}

fn instantiate_builtin(ty: HarnessType, init: &HarnessRegistryInit) -> Arc<dyn Harness> {
    match ty {
        HarnessType::Antigravity => Arc::new(AntigravityHarness::new(init.client_identity.clone())),
        HarnessType::Claude => Arc::new(ClaudeHarness::new()),
        HarnessType::Codex => Arc::new(CodexHarness::new(init.client_identity.clone())),
        HarnessType::Dsh => Arc::new(DshHarness::new()),
        HarnessType::Acp => Arc::new(AcpHarness::new(init.client_identity.clone())),
    }
}

/// Optional test overrides injecting fake Codex or DSH pools/connectors into [`builtin_registry_with_overrides`].
#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
pub struct HarnessTestOverrides {
    pub codex_pool: Option<Arc<CodexProcessPool>>,
    pub dsh_pool: Option<Arc<DshProcessPool>>,
    pub codex_connector: Option<Arc<dyn CodexServerConnector>>,
    pub dsh_connector: Option<Arc<dyn DshServerConnector>>,
}

/// Builds a [`HarnessRegistry`] with optional fake Codex/DSH pools or connectors for tests.
#[cfg(any(test, feature = "test-support"))]
pub fn builtin_registry_with_overrides(
    init: HarnessRegistryInit,
    mut overrides: HarnessTestOverrides,
) -> Arc<HarnessRegistry> {
    let harnesses = HarnessType::ALL
        .iter()
        .copied()
        .map(|ty| -> Arc<dyn Harness> {
            match ty {
                HarnessType::Codex => {
                    if let Some(pool) = overrides.codex_pool.take() {
                        Arc::new(CodexHarness::with_pool(pool))
                    } else if let Some(connector) = overrides.codex_connector.take() {
                        Arc::new(CodexHarness::with_connector(
                            connector,
                            init.client_identity.clone(),
                        ))
                    } else {
                        Arc::new(CodexHarness::new(init.client_identity.clone()))
                    }
                }
                HarnessType::Dsh => {
                    if let Some(pool) = overrides.dsh_pool.take() {
                        Arc::new(DshHarness::with_pool(pool))
                    } else if let Some(connector) = overrides.dsh_connector.take() {
                        Arc::new(DshHarness::with_connector(connector))
                    } else {
                        Arc::new(DshHarness::new())
                    }
                }
                other => instantiate_builtin(other, &init),
            }
        })
        .collect();

    Arc::new(HarnessRegistry::from_harnesses(harnesses))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;

    use nmd_base::id::{ExternalChatId, ProviderId};
    use nmd_protocol::chat::{McpToolTarget, TranscriptItem};
    use nmd_protocol::provider::HarnessType;
    use nmd_protocol::workspace::ExternalChatCandidate;
    use nmd_storage::blob_store::BlobStore;
    use nmd_storage::provider::BUILTIN_ANTIGRAVITY_PROVIDER_ID;
    use tempfile::tempdir;

    use super::*;

    fn test_registry() -> Arc<HarnessRegistry> {
        builtin_registry(HarnessRegistryInit::default())
    }

    fn harness_of(reg: &HarnessRegistry, ty: HarnessType) -> &Arc<dyn Harness> {
        reg.get(ty).expect("registered harness")
    }

    #[test]
    fn builtin_registry_registers_every_harness_and_builds_default_profiles() {
        let reg = test_registry();
        assert_eq!(reg.all().len(), HarnessType::COUNT);

        for &ty in HarnessType::ALL {
            let harness = harness_of(&reg, ty);
            assert_eq!(harness.ty(), ty);
            assert_eq!(harness.descriptor().ty, ty);
            assert!(!harness.descriptor().display_name.is_empty());
            assert!(!harness.templates().is_empty());
            assert_eq!(harness.default_options(None).ty(), ty);
            assert!(harness.config_ops().default_mode_option().is_mode());
        }

        let builtins = reg.default_builtin_providers();
        let ids: Vec<&str> = builtins.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["antigravity", "claude", "codex", "dsh"]);
        assert_eq!(
            reg.default_provider_id(),
            Some(ProviderId::from(BUILTIN_ANTIGRAVITY_PROVIDER_ID))
        );
    }

    #[test]
    fn antigravity_full_load_reads_full_transcript_instead_of_truncated_compact_file() {
        let reg = test_registry();
        let temp = tempdir().expect("temp dir");
        let ag_root = temp.path().join("ag-root");

        let logs_dir = ag_root
            .join("brain")
            .join("conv-full")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs_dir).expect("logs dir");

        let compact_path = logs_dir.join("transcript.jsonl");
        let full_path = logs_dir.join("transcript_full.jsonl");

        fs::write(
            &compact_path,
            concat!(
                r#"{"role":"user","timestamp":"2026-04-01T12:00:00Z","text":"Run build"}"#,
                "\n",
                r#"{"role":"assistant","timestamp":"2026-04-01T12:00:01Z","text":"TRUNCATED_COMPACT_REPLY"}"#,
                "\n",
            ),
        )
        .expect("write compact");

        fs::write(
            &full_path,
            concat!(
                r#"{"role":"user","timestamp":"2026-04-01T12:00:00Z","text":"Run build"}"#,
                "\n",
                r#"{"role":"assistant","timestamp":"2026-04-01T12:00:01Z","text":"COMPLETE_UNTRUNCATED_OUTPUT_PAYLOAD"}"#,
                "\n",
            ),
        )
        .expect("write full");

        let ag_archive = harness_of(&reg, HarnessType::Antigravity)
            .archive()
            .expect("ag archive");

        let candidate = ExternalChatCandidate {
            source: HarnessType::Antigravity,
            provider_type: HarnessType::Antigravity,
            backend_id: HarnessType::Antigravity.as_str().to_string(),
            external_chat_id: ExternalChatId::from("conv-full"),
            title: "Run build".to_string(),
            cwd: Some("/tmp/ws".to_string()),
            cwd_matches_workspace: true,
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_001_000,
            message_count: Some(2),
            preview_snippet: None,
            model: None,
            git_branch: None,
            file_path: Some(full_path.to_string_lossy().into_owned()),
            file_size_bytes: None,
            matched_provider_ids: Some(vec![ProviderId::from("antigravity")]),
            already_imported: false,
            existing_chat_id: None,
            existing_lifecycle: None,
            was_deleted: false,
            is_bot: false,
            has_external_update: None,
        };

        let preview = ag_archive
            .preview_file_blocking(&candidate, 10)
            .expect("preview");

        assert!(
            preview
                .messages
                .iter()
                .any(|m| m.text == "TRUNCATED_COMPACT_REPLY")
        );

        let blobs = BlobStore::open(temp.path().join("blobs")).expect("open blob store");
        let items = ag_archive.load_full_file_blocking(&candidate, &blobs);

        let assistant_text = items
            .iter()
            .find_map(|item| match item {
                TranscriptItem::AssistantMessage(msg) => Some(msg.text.as_str()),
                _ => None,
            })
            .expect("assistant message");
        assert_eq!(assistant_text, "COMPLETE_UNTRUNCATED_OUTPUT_PAYLOAD");
    }

    #[test]
    fn archive_full_load_preserves_tool_metadata_from_raw_jsonl() {
        let reg = test_registry();
        let temp = tempdir().expect("temp dir");
        let blobs = BlobStore::open(temp.path().join("blobs")).expect("open blob store");

        let make_candidate = |source: HarnessType, id: &str, path: &Path| ExternalChatCandidate {
            source,
            provider_type: source,
            backend_id: source.as_str().to_string(),
            external_chat_id: ExternalChatId::from(id),
            title: "Full load test".to_string(),
            cwd: Some("/tmp/ws".to_string()),
            cwd_matches_workspace: true,
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_001_000,
            message_count: Some(2),
            preview_snippet: None,
            model: None,
            git_branch: None,
            file_path: Some(path.to_string_lossy().into_owned()),
            file_size_bytes: None,
            matched_provider_ids: None,
            already_imported: false,
            existing_chat_id: None,
            existing_lifecycle: None,
            was_deleted: false,
            is_bot: false,
            has_external_update: None,
        };

        // Antigravity JSONL: update_focus + call_mcp_tool through full load_full_file_blocking.
        let ag_path = temp.path().join("ag_transcript_full.jsonl");

        fs::write(
            &ag_path,
            concat!(
                r#"{"role":"user","timestamp":"2026-04-01T12:00:00Z","text":"Check issues"}"#,
                "\n",
                r#"{"role":"assistant","timestamp":"2026-04-01T12:00:01Z","toolCalls":[{"id":"ag-focus","name":"update_focus","args":{"focus":"Auditing build"}},{"id":"ag-mcp","name":"call_mcp_tool","args":{"ServerName":"github","ToolName":"list_issues","Arguments":{"query":"gpui"}}}]}"#,
                "\n",
            ),
        )
        .expect("write ag jsonl");

        let ag_archive = harness_of(&reg, HarnessType::Antigravity)
            .archive()
            .expect("ag archive");
        let ag_items = ag_archive.load_full_file_blocking(
            &make_candidate(HarnessType::Antigravity, "ag-meta", &ag_path),
            &blobs,
        );

        let ag_focus = ag_items
            .iter()
            .find_map(|item| match item {
                TranscriptItem::ToolCall(tc) if tc.tool_call_id.as_str() == "ag-focus" => Some(tc),
                _ => None,
            })
            .expect("loaded update_focus");
        assert!(ag_focus.is_internal_progress);
        assert_eq!(ag_focus.focus_label.as_deref(), Some("Auditing build"));

        let ag_mcp = ag_items
            .iter()
            .find_map(|item| match item {
                TranscriptItem::ToolCall(tc) if tc.tool_call_id.as_str() == "ag-mcp" => Some(tc),
                _ => None,
            })
            .expect("loaded call_mcp_tool");

        assert_eq!(
            ag_mcp.mcp_target,
            Some(McpToolTarget {
                server_name: "github".to_string(),
                tool_name: Some("list_issues".to_string()),
            })
        );
        assert_eq!(ag_mcp.input_summary.as_deref(), Some("gpui"));

        // Claude JSONL: Read image through full load_full_file_blocking.
        let claude_path = temp.path().join("claude_session.jsonl");

        fs::write(
            &claude_path,
            concat!(
                r#"{"type":"user","cwd":"/tmp/ws","timestamp":"2026-04-01T12:00:00Z","message":{"role":"user","content":"Inspect chart"}}"#,
                "\n",
                r#"{"type":"assistant","cwd":"/tmp/ws","timestamp":"2026-04-01T12:00:01Z","message":{"role":"assistant","content":[{"type":"tool_use","id":"cl-img","name":"Read","input":{"file_path":"/tmp/chart.png"}}]}}"#,
                "\n",
            ),
        )
        .expect("write claude jsonl");

        let claude_archive = harness_of(&reg, HarnessType::Claude)
            .archive()
            .expect("claude archive");
        let claude_items = claude_archive.load_full_file_blocking(
            &make_candidate(HarnessType::Claude, "cl-meta", &claude_path),
            &blobs,
        );

        let claude_read = claude_items
            .iter()
            .find_map(|item| match item {
                TranscriptItem::ToolCall(tc) if tc.tool_call_id.as_str() == "cl-img" => Some(tc),
                _ => None,
            })
            .expect("loaded Read image");

        assert_eq!(
            claude_read.local_image_paths,
            Some(vec!["/tmp/chart.png".to_string()])
        );
        assert_eq!(claude_read.input_summary.as_deref(), Some("tmp/chart.png"));
    }
}
