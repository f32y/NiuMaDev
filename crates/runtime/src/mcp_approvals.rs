use std::collections::BTreeMap;

use nmd_protocol::chat::{
    MCP_ALLOW_ALWAYS_OPTION_ID, MCP_ALLOW_SESSION_OPTION_ID, PermissionOption,
    PermissionOptionKind, is_client_mcp_approval_option_id,
};
use nmd_protocol::mcp::{
    McpPermissionTarget, McpServerApproval, PersistedMcpApprovals, normalize_mcp_server_key,
};
use nmd_storage::database::SqliteDatabase;
use nmd_storage::error::StorageError;
use serde_json::{Map, Value};
use tracing::warn;

const ACP_MCP_WRAPPER_TOOLS: &[&str] = &[
    "call_mcp_tool",
    "list_resources",
    "read_resource",
    "mcp_call",
];

/// Parses structured MCP server/tool identifiers encoded in a tool name, such as
/// `mcp__<server>__<tool>` (Claude / DSH / OpenCode / Codex) or `mcp:<server>/<tool>`.
pub fn parse_mcp_tool_name(tool_name: &str) -> Option<McpPermissionTarget> {
    let trimmed = tool_name.trim();

    if trimmed.is_empty() {
        return None;
    }

    let lower = trimmed.to_ascii_lowercase();

    if lower.starts_with("mcp__") {
        let rest = &trimmed[5..];

        if let Some((server, tool)) = rest.split_once("__") {
            return McpPermissionTarget::new(server, Some(tool.to_string()));
        }
    }

    if lower.starts_with("mcp:") || lower.starts_with("mcp/") {
        let rest = &trimmed[4..];

        if let Some((server, tool)) = rest.split_once('/') {
            return McpPermissionTarget::new(server, Some(tool.to_string()));
        }

        if let Some((server, tool)) = rest.split_once(':') {
            return McpPermissionTarget::new(server, Some(tool.to_string()));
        }
    }

    if lower.starts_with("mcp_") && !lower.starts_with("mcp__") {
        let rest = &trimmed[4..];

        if let Some((server, tool)) = rest.split_once('_')
            && !server.is_empty()
            && !tool.is_empty()
        {
            return McpPermissionTarget::new(server, Some(tool.to_string()));
        }
    }

    None
}

/// Extracts an MCP permission target from a tool name and optional raw JSON input
/// (used by Claude and DSH permission normalizers).
pub fn extract_mcp_target_from_tool_and_input(
    tool_name: &str,
    input: Option<&Value>,
) -> Option<McpPermissionTarget> {
    if let Some(target) = parse_mcp_tool_name(tool_name) {
        return Some(target);
    }

    let lower = tool_name.trim().to_ascii_lowercase();

    if ACP_MCP_WRAPPER_TOOLS.contains(&lower.as_str())
        && let Some(obj) = input.and_then(Value::as_object)
        && let Some((server, tool)) = extract_server_and_tool_from_object(obj)
    {
        let resolved_tool = tool.or_else(|| {
            (!lower.eq("call_mcp_tool") && !lower.eq("mcp_call")).then(|| tool_name.to_string())
        });

        return McpPermissionTarget::new(server, resolved_tool);
    }

    None
}

/// Extracts an MCP permission target from ACP `toolCall` fields and optional request `_meta`.
pub fn extract_mcp_target_from_acp_fields(
    fields: Option<&Map<String, Value>>,
    request_meta: Option<&Map<String, Value>>,
) -> Option<McpPermissionTarget> {
    let raw_name = fields.and_then(extract_acp_tool_name);

    if let Some(name) = raw_name.as_deref()
        && let Some(target) = parse_mcp_tool_name(name)
    {
        return Some(target);
    }

    let lower_name = raw_name
        .as_deref()
        .map(|name| name.trim().to_ascii_lowercase());

    let is_wrapper_tool = lower_name
        .as_deref()
        .is_some_and(|name| ACP_MCP_WRAPPER_TOOLS.contains(&name));

    let title_mentions_mcp = fields
        .and_then(|obj| obj.get("title"))
        .and_then(Value::as_str)
        .is_some_and(|title| title.to_ascii_lowercase().contains("mcp"));

    let input_candidates = [
        fields
            .and_then(|obj| obj.get("rawInput"))
            .and_then(Value::as_object),
        fields
            .and_then(|obj| obj.get("args"))
            .and_then(Value::as_object),
    ];

    for input_obj in input_candidates.into_iter().flatten() {
        if let Some((server, tool)) = extract_server_and_tool_from_object(input_obj) {
            let has_resource_hint = input_obj.contains_key("Uri") || input_obj.contains_key("uri");

            if is_wrapper_tool || tool.is_some() || title_mentions_mcp || has_resource_hint {
                let resolved_tool = tool.or_else(|| {
                    raw_name
                        .as_deref()
                        .filter(|name| {
                            !name.eq_ignore_ascii_case("call_mcp_tool")
                                && !name.eq_ignore_ascii_case("mcp_call")
                        })
                        .map(str::to_string)
                });

                return McpPermissionTarget::new(server, resolved_tool);
            }
        }
    }

    let meta_candidates = [
        fields
            .and_then(|obj| obj.get("_meta"))
            .and_then(Value::as_object),
        request_meta,
    ];

    for meta in meta_candidates.into_iter().flatten() {
        if let Some((server, tool)) = extract_server_and_tool_from_meta(meta) {
            let resolved_tool = tool.or_else(|| {
                raw_name
                    .as_deref()
                    .filter(|name| {
                        !name.eq_ignore_ascii_case("call_mcp_tool")
                            && !name.eq_ignore_ascii_case("mcp_call")
                    })
                    .map(str::to_string)
            });

            return McpPermissionTarget::new(server, resolved_tool);
        }
    }

    None
}

fn extract_acp_tool_name(fields: &Map<String, Value>) -> Option<String> {
    for key in ["name", "toolName"] {
        if let Some(val) = fields
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
        {
            return Some(val.to_string());
        }
    }

    if let Some(meta) = fields.get("_meta").and_then(Value::as_object) {
        for key in ["toolName", "name"] {
            if let Some(val) = meta
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
            {
                return Some(val.to_string());
            }
        }
    }

    None
}

fn extract_server_and_tool_from_object(
    obj: &Map<String, Value>,
) -> Option<(String, Option<String>)> {
    let server = [
        "ServerName",
        "serverName",
        "server_name",
        "mcpServer",
        "mcp_server",
    ]
    .into_iter()
    .find_map(|key| {
        obj.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .map(str::to_string)
    })?;

    let tool = ["ToolName", "toolName", "tool_name"]
        .into_iter()
        .find_map(|key| {
            obj.get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(str::to_string)
        });

    Some((server, tool))
}

fn extract_server_and_tool_from_meta(
    meta: &Map<String, Value>,
) -> Option<(String, Option<String>)> {
    if let Some(direct) = extract_server_and_tool_from_object(meta) {
        return Some(direct);
    }

    for nested_key in ["mcp", "antigravity"] {
        if let Some(nested) = meta.get(nested_key).and_then(Value::as_object)
            && let Some(found) = extract_server_and_tool_from_object(nested)
        {
            return Some(found);
        }
    }

    None
}

/// Finds the best native one-shot allow option ID to forward to the underlying agent driver.
/// Prefers `AllowOnce` so NiuMaDev stays the single source of truth for persistent MCP approvals.
pub fn find_native_mcp_allow_option_id(options: &[PermissionOption]) -> Option<String> {
    options
        .iter()
        .find(|opt| {
            opt.kind == PermissionOptionKind::AllowOnce
                && !is_client_mcp_approval_option_id(&opt.option_id)
        })
        .or_else(|| {
            options.iter().find(|opt| {
                opt.kind == PermissionOptionKind::AllowAlways
                    && !is_client_mcp_approval_option_id(&opt.option_id)
            })
        })
        .map(|opt| opt.option_id.clone())
}

/// Rewrites a driver's permission options for client-managed MCP review:
/// strips any driver-native `AllowAlways` option (avoiding duplicates and external shadow rules)
/// and inserts NiuMaDev's `Allow in this session` and `Always allow` options right after
/// the native `AllowOnce` option.
pub fn inject_client_mcp_permission_options(
    options: Vec<PermissionOption>,
) -> Vec<PermissionOption> {
    let mut rewritten: Vec<PermissionOption> = options
        .into_iter()
        .filter(|opt| {
            opt.kind != PermissionOptionKind::AllowAlways
                && !is_client_mcp_approval_option_id(&opt.option_id)
        })
        .collect();

    let insert_pos = rewritten
        .iter()
        .rposition(|opt| opt.kind == PermissionOptionKind::AllowOnce)
        .map(|idx| idx + 1)
        .unwrap_or(0);

    let extra = [
        PermissionOption {
            option_id: MCP_ALLOW_SESSION_OPTION_ID.to_string(),
            name: "Allow in this session".to_string(),
            kind: PermissionOptionKind::Other,
            warning: None,
        },
        PermissionOption {
            option_id: MCP_ALLOW_ALWAYS_OPTION_ID.to_string(),
            name: "Always allow".to_string(),
            kind: PermissionOptionKind::AllowAlways,
            warning: None,
        },
    ];

    rewritten.splice(insert_pos..insert_pos, extra);

    rewritten
}

/// Process-wide in-memory mirror of persisted "Always allow" MCP server approvals.
#[derive(Clone, Debug, Default)]
pub struct McpApprovalStore {
    always_allowed: BTreeMap<String, McpServerApproval>,
}

impl McpApprovalStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_persisted(persisted: PersistedMcpApprovals) -> Self {
        let mut store = Self::new();

        for entry in persisted.always_allowed_servers {
            if let Some(key) = normalize_mcp_server_key(&entry.server_name) {
                store.always_allowed.insert(
                    key,
                    McpServerApproval {
                        server_name: entry.server_name.trim().to_string(),
                        approved_at_ms: entry.approved_at_ms,
                    },
                );
            }
        }

        store
    }

    pub fn load_from_db(db: &SqliteDatabase) -> Self {
        match db.get_mcp_approvals() {
            Ok(persisted) => Self::from_persisted(persisted),
            Err(error) => {
                warn!(%error, "failed to load persisted mcp_approvals; starting empty");

                Self::new()
            }
        }
    }

    pub fn is_always_allowed(&self, server_name: &str) -> bool {
        normalize_mcp_server_key(server_name)
            .is_some_and(|key| self.always_allowed.contains_key(&key))
    }

    pub fn grant_always_allow(
        &mut self,
        server_name: &str,
        approved_at_ms: u64,
    ) -> Option<McpServerApproval> {
        let key = normalize_mcp_server_key(server_name)?;

        let record = McpServerApproval {
            server_name: server_name.trim().to_string(),
            approved_at_ms,
        };

        self.always_allowed.insert(key, record.clone());

        Some(record)
    }

    pub fn revoke_always_allow(&mut self, server_name: &str) -> bool {
        normalize_mcp_server_key(server_name)
            .and_then(|key| self.always_allowed.remove(&key))
            .is_some()
    }

    pub fn clear_all(&mut self) -> bool {
        if self.always_allowed.is_empty() {
            return false;
        }

        self.always_allowed.clear();

        true
    }

    pub fn list_approvals(&self) -> Vec<McpServerApproval> {
        self.always_allowed.values().cloned().collect()
    }

    pub fn to_persisted(&self) -> PersistedMcpApprovals {
        PersistedMcpApprovals {
            always_allowed_servers: self.list_approvals(),
        }
    }

    pub fn persist_to_db(
        &self,
        db: &SqliteDatabase,
        updated_at_ms: u64,
    ) -> Result<(), StorageError> {
        db.set_mcp_approvals(&self.to_persisted(), updated_at_ms)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn parses_double_underscore_and_colon_mcp_tool_names() {
        assert_eq!(
            parse_mcp_tool_name("mcp__fastsh__run_batch"),
            Some(McpPermissionTarget {
                server_name: "fastsh".to_string(),
                tool_name: Some("run_batch".to_string()),
            })
        );

        assert_eq!(
            parse_mcp_tool_name("mcp__my_server__nested__tool"),
            Some(McpPermissionTarget {
                server_name: "my_server".to_string(),
                tool_name: Some("nested__tool".to_string()),
            })
        );

        assert_eq!(
            parse_mcp_tool_name("mcp:renderdoc/open_capture"),
            Some(McpPermissionTarget {
                server_name: "renderdoc".to_string(),
                tool_name: Some("open_capture".to_string()),
            })
        );

        assert_eq!(parse_mcp_tool_name("run_command"), None);
        assert_eq!(parse_mcp_tool_name("edit_file"), None);
    }

    #[test]
    fn extracts_antigravity_lazy_mcp_call_from_acp_fields() {
        let raw = json!({
            "name": "call_mcp_tool",
            "title": "MCP Tool run",
            "rawInput": {
                "ServerName": "fastsh",
                "ToolName": "run",
                "Arguments": { "cmd": "echo hi" }
            }
        });

        let target = extract_mcp_target_from_acp_fields(raw.as_object(), None);

        assert_eq!(
            target,
            Some(McpPermissionTarget {
                server_name: "fastsh".to_string(),
                tool_name: Some("run".to_string()),
            })
        );
    }

    #[test]
    fn extracts_antigravity_mcp_resource_call_from_acp_fields() {
        let raw = json!({
            "name": "read_resource",
            "title": "Read MCP resource",
            "args": {
                "ServerName": "renderdoc",
                "Uri": "capture://latest"
            }
        });

        let target = extract_mcp_target_from_acp_fields(raw.as_object(), None);

        assert_eq!(
            target,
            Some(McpPermissionTarget {
                server_name: "renderdoc".to_string(),
                tool_name: Some("read_resource".to_string()),
            })
        );
    }

    #[test]
    fn ignores_non_mcp_acp_tool_call() {
        let raw = json!({
            "name": "run_command",
            "title": "Run cargo test",
            "rawInput": { "CommandLine": "cargo test" }
        });

        assert_eq!(
            extract_mcp_target_from_acp_fields(raw.as_object(), None),
            None
        );
    }

    #[test]
    fn injects_session_and_always_options_and_strips_driver_allow_always() {
        let options = vec![
            PermissionOption {
                option_id: "allow_once".to_string(),
                name: "Allow once".to_string(),
                kind: PermissionOptionKind::AllowOnce,
                warning: None,
            },
            PermissionOption {
                option_id: "allow_always".to_string(),
                name: "Always allow".to_string(),
                kind: PermissionOptionKind::AllowAlways,
                warning: None,
            },
            PermissionOption {
                option_id: "reject_once".to_string(),
                name: "Deny".to_string(),
                kind: PermissionOptionKind::RejectOnce,
                warning: None,
            },
        ];

        assert_eq!(
            find_native_mcp_allow_option_id(&options).as_deref(),
            Some("allow_once")
        );

        let rewritten = inject_client_mcp_permission_options(options);
        let ids: Vec<&str> = rewritten.iter().map(|opt| opt.option_id.as_str()).collect();

        assert_eq!(
            ids,
            vec![
                "allow_once",
                MCP_ALLOW_SESSION_OPTION_ID,
                MCP_ALLOW_ALWAYS_OPTION_ID,
                "reject_once",
            ]
        );
    }

    #[test]
    fn approval_store_matches_case_insensitively_and_roundtrips_sqlite() {
        let db = SqliteDatabase::open_in_memory().expect("in-memory sqlite");

        let mut store = McpApprovalStore::load_from_db(&db);

        assert!(!store.is_always_allowed("fastsh"));

        store.grant_always_allow("FastSh", 1234);

        assert!(store.is_always_allowed("fastsh"));
        assert!(store.is_always_allowed("FASTSH"));

        store.persist_to_db(&db, 1234).expect("persist");

        let reloaded = McpApprovalStore::load_from_db(&db);

        assert!(reloaded.is_always_allowed("fastsh"));
        assert_eq!(reloaded.list_approvals().len(), 1);
        assert_eq!(reloaded.list_approvals()[0].server_name, "FastSh");
    }
}
