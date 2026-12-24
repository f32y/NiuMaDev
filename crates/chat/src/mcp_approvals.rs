use std::collections::BTreeMap;
use std::sync::Arc;

use nmd_base::format::{collapse_whitespace_truncated, truncate_chars_bounded};
use nmd_protocol::chat::{
    MCP_ALLOW_ALWAYS_OPTION_ID, MCP_ALLOW_SESSION_OPTION_ID, McpPermissionTarget, PermissionOption,
    PermissionOptionType, is_client_mcp_approval_option_id,
};
use nmd_storage::DbRead;
use nmd_storage::mcp::{McpServerApproval, PersistedMcpApprovals, normalize_mcp_server_key};
use serde_json::{Map, Value};
use tokio::sync::watch;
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
            opt.option_type == PermissionOptionType::AllowOnce
                && !is_client_mcp_approval_option_id(&opt.option_id)
        })
        .or_else(|| {
            options.iter().find(|opt| {
                opt.option_type == PermissionOptionType::AllowAlways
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
            opt.option_type != PermissionOptionType::AllowAlways
                && !is_client_mcp_approval_option_id(&opt.option_id)
        })
        .collect();

    let insert_pos = rewritten
        .iter()
        .rposition(|opt| opt.option_type == PermissionOptionType::AllowOnce)
        .map(|idx| idx + 1)
        .unwrap_or(0);

    let extra = [
        PermissionOption {
            option_id: MCP_ALLOW_SESSION_OPTION_ID.to_string(),
            name: "Allow in this session".to_string(),
            option_type: PermissionOptionType::Other,
            warning: None,
        },
        PermissionOption {
            option_id: MCP_ALLOW_ALWAYS_OPTION_ID.to_string(),
            name: "Always allow".to_string(),
            option_type: PermissionOptionType::AllowAlways,
            warning: None,
        },
    ];

    rewritten.splice(insert_pos..insert_pos, extra);

    rewritten
}

/// Process-wide in-memory mirror of persisted "Always allow" MCP server approvals.
///
/// Publishes immutable `Arc<[McpServerApproval]>` snapshots over a `tokio::sync::watch`
/// channel on every mutation so UI views read and subscribe lock-free.
#[derive(Debug)]
pub struct McpApprovalStore {
    always_allowed: BTreeMap<String, McpServerApproval>,
    snapshot_tx: watch::Sender<Arc<[McpServerApproval]>>,
}

impl Default for McpApprovalStore {
    fn default() -> Self {
        let (snapshot_tx, _) = watch::channel(Arc::from([]));

        Self {
            always_allowed: BTreeMap::new(),
            snapshot_tx,
        }
    }
}

impl McpApprovalStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_persisted(persisted: PersistedMcpApprovals) -> Self {
        let mut store = Self::new();

        store.replace_with_persisted(persisted);

        store
    }

    /// Replaces the in-memory approvals from persisted records while preserving existing
    /// `watch` subscribers and publishing the refreshed snapshot.
    pub fn replace_with_persisted(&mut self, persisted: PersistedMcpApprovals) {
        self.always_allowed.clear();

        for entry in persisted.always_allowed_servers {
            if let Some(key) = normalize_mcp_server_key(&entry.server_name) {
                self.always_allowed.insert(
                    key,
                    McpServerApproval {
                        server_name: entry.server_name.trim().to_string(),
                        approved_at_ms: entry.approved_at_ms,
                    },
                );
            }
        }

        self.publish_snapshot();
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn load_from_db(db: DbRead<'_>) -> Self {
        match db.get_mcp_approvals() {
            Ok(persisted) => Self::from_persisted(persisted),
            Err(error) => {
                warn!(%error, "failed to load persisted mcp_approvals; starting empty");

                Self::new()
            }
        }
    }

    pub fn subscribe(&self) -> watch::Receiver<Arc<[McpServerApproval]>> {
        self.snapshot_tx.subscribe()
    }

    fn publish_snapshot(&self) {
        let next: Arc<[McpServerApproval]> = self.list_approvals().into();

        self.snapshot_tx.send_replace(next);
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
        self.publish_snapshot();

        Some(record)
    }

    pub fn revoke_always_allow(&mut self, server_name: &str) -> bool {
        let removed = normalize_mcp_server_key(server_name)
            .and_then(|key| self.always_allowed.remove(&key))
            .is_some();

        if removed {
            self.publish_snapshot();
        }

        removed
    }

    pub fn clear_all(&mut self) -> bool {
        if self.always_allowed.is_empty() {
            return false;
        }

        self.always_allowed.clear();
        self.publish_snapshot();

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
}

const MAX_TOOL_TITLE_DETAIL_CHARS: usize = 100;
const MAX_TOOL_INPUT_TEXT_CHARS: usize = 4_096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormattedMcpToolDisplay {
    pub title: String,
    pub input_text: Option<String>,
}

/// Formats a concise `server/tool: <summary>` title and full expandable `input_text` for an MCP
/// tool invocation.
pub fn format_mcp_tool_display(
    server_name: &str,
    tool_name: Option<&str>,
    raw_input: Option<&Value>,
) -> FormattedMcpToolDisplay {
    let server = server_name.trim();

    let prefix = match tool_name.map(str::trim).filter(|name| !name.is_empty()) {
        Some(tool) if !server.is_empty() => format!("{server}/{tool}"),
        Some(tool) => tool.to_string(),
        None => server.to_string(),
    };

    let (summary, input_text) = extract_mcp_input_summary_and_text(raw_input);

    let title = match summary {
        Some(detail) if !detail.is_empty() && !prefix.is_empty() => format!("{prefix}: {detail}"),
        Some(detail) if !detail.is_empty() => detail,
        _ => prefix,
    };

    FormattedMcpToolDisplay { title, input_text }
}

/// Extracts a concise single-line summary and full display text from an MCP tool's raw input,
/// unwrapping nested `Arguments` / `ArgumentsJson` / `args` objects or JSON strings when present.
pub fn extract_mcp_input_summary_and_text(
    raw_input: Option<&Value>,
) -> (Option<String>, Option<String>) {
    let Some(unwrapped) = unwrap_mcp_arguments_value(raw_input) else {
        return (None, None);
    };

    match &unwrapped {
        Value::Object(args) => {
            if args.is_empty() {
                return (None, None);
            }

            if let Some(cmd) =
                extract_str_from_keys(args, &["cmd", "command", "CommandLine", "commandLine"])
            {
                let action = extract_str_from_keys(args, &["action"]);

                let summary = match action {
                    Some(act) => format!(
                        "{act}: {}",
                        single_line_truncate(
                            cmd,
                            MAX_TOOL_TITLE_DETAIL_CHARS.saturating_sub(act.len() + 2)
                        )
                    ),
                    None => single_line_truncate(cmd, MAX_TOOL_TITLE_DETAIL_CHARS),
                };

                let input_text = if action.is_some() {
                    format_pretty_json_bounded(&unwrapped)
                } else {
                    Some(truncate_chars_bounded(cmd, MAX_TOOL_INPUT_TEXT_CHARS))
                };

                return (Some(summary), input_text);
            }

            if let Some((summary, input_text)) = extract_batch_commands(args) {
                return (Some(summary), Some(input_text));
            }

            if let Some(primary) = extract_str_from_keys(
                args,
                &[
                    "query",
                    "Query",
                    "pattern",
                    "path",
                    "Path",
                    "file_path",
                    "AbsolutePath",
                    "TargetFile",
                    "uri",
                    "Uri",
                    "url",
                    "Url",
                    "action",
                    "Prompt",
                    "prompt",
                    "message",
                    "Message",
                    "title",
                    "name",
                    "id",
                ],
            ) {
                let summary = single_line_truncate(primary, MAX_TOOL_TITLE_DETAIL_CHARS);
                let input_text = format_pretty_json_bounded(&unwrapped);

                return (Some(summary), input_text);
            }

            let summary = format_compact_object_summary(args).or_else(|| {
                serde_json::to_string(&unwrapped)
                    .ok()
                    .map(|raw| single_line_truncate(&raw, MAX_TOOL_TITLE_DETAIL_CHARS))
            });

            let input_text = format_pretty_json_bounded(&unwrapped);

            (summary, input_text)
        }
        Value::String(text) => {
            let trimmed = text.trim();

            if trimmed.is_empty() {
                (None, None)
            } else {
                (
                    Some(single_line_truncate(trimmed, MAX_TOOL_TITLE_DETAIL_CHARS)),
                    Some(truncate_chars_bounded(trimmed, MAX_TOOL_INPUT_TEXT_CHARS)),
                )
            }
        }
        Value::Null => (None, None),
        other => {
            let compact = serde_json::to_string(other)
                .ok()
                .map(|raw| single_line_truncate(&raw, MAX_TOOL_TITLE_DETAIL_CHARS));

            let input_text = format_pretty_json_bounded(other);

            (compact, input_text)
        }
    }
}

/// Extracts a shell command string from a tool's raw JSON input object.
pub fn extract_shell_command_input(raw_input: Option<&Value>) -> Option<String> {
    let obj = raw_input?.as_object()?;
    let cmd = extract_str_from_keys(obj, &["CommandLine", "commandLine", "command", "cmd"])?;

    Some(truncate_chars_bounded(cmd, MAX_TOOL_INPUT_TEXT_CHARS))
}

fn unwrap_mcp_arguments_value(raw_input: Option<&Value>) -> Option<Value> {
    let raw = raw_input?;

    match raw {
        Value::Object(obj) => {
            for key in [
                "Arguments",
                "arguments",
                "ArgumentsJson",
                "argumentsJson",
                "args",
                "input",
            ] {
                if let Some(val) = obj.get(key)
                    && !val.is_null()
                {
                    return parse_maybe_json_value(val);
                }
            }

            let mut filtered = Map::new();

            for (key, value) in obj {
                if matches!(
                    key.as_str(),
                    "ServerName"
                        | "serverName"
                        | "server_name"
                        | "mcpServer"
                        | "mcp_server"
                        | "ToolName"
                        | "toolName"
                        | "tool_name"
                ) {
                    continue;
                }

                filtered.insert(key.clone(), value.clone());
            }

            (!filtered.is_empty()).then_some(Value::Object(filtered))
        }
        Value::String(_) => parse_maybe_json_value(raw),
        Value::Null => None,
        other => Some(other.clone()),
    }
}

fn parse_maybe_json_value(val: &Value) -> Option<Value> {
    match val {
        Value::String(text) => {
            let trimmed = text.trim();

            if trimmed.is_empty() {
                return None;
            }

            if (trimmed.starts_with('{') || trimmed.starts_with('['))
                && let Ok(parsed) = serde_json::from_str::<Value>(trimmed)
            {
                return Some(parsed);
            }

            Some(Value::String(trimmed.to_string()))
        }
        Value::Null => None,
        other => Some(other.clone()),
    }
}

fn extract_str_from_keys<'a>(obj: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| {
        obj.get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
    })
}

fn extract_batch_commands(args: &Map<String, Value>) -> Option<(String, String)> {
    let mut entries: Vec<(Option<&str>, &str)> = Vec::new();

    if let Some(cmds) = args.get("cmds").and_then(Value::as_array) {
        for item in cmds {
            if let Some(cmd) = item.as_str().map(str::trim).filter(|val| !val.is_empty()) {
                entries.push((None, cmd));
            }
        }
    } else if let Some(jobs) = args.get("jobs").and_then(Value::as_array) {
        for job in jobs {
            if let Some(obj) = job.as_object()
                && let Some(cmd) =
                    extract_str_from_keys(obj, &["cmd", "command", "CommandLine", "commandLine"])
            {
                let id = extract_str_from_keys(obj, &["id"]);

                entries.push((id, cmd));
            }
        }
    }

    let first = entries.first()?.1;

    let summary = if entries.len() == 1 {
        single_line_truncate(first, MAX_TOOL_TITLE_DETAIL_CHARS)
    } else {
        format!(
            "{} (+{} more)",
            single_line_truncate(first, 76),
            entries.len() - 1
        )
    };

    let input_text = if entries.len() == 1 {
        truncate_chars_bounded(first, MAX_TOOL_INPUT_TEXT_CHARS)
    } else {
        let joined = entries
            .iter()
            .enumerate()
            .map(|(idx, (id, cmd))| match id {
                Some(label) => format!("[{label}] {cmd}"),
                None => format!("{}. {cmd}", idx + 1),
            })
            .collect::<Vec<_>>()
            .join("\n");

        truncate_chars_bounded(&joined, MAX_TOOL_INPUT_TEXT_CHARS)
    };

    Some((summary, input_text))
}

fn format_compact_object_summary(args: &Map<String, Value>) -> Option<String> {
    let mut parts = Vec::new();

    for (key, value) in args {
        let rendered = match value {
            Value::String(s) => {
                let trimmed = s.trim();

                if trimmed.is_empty() {
                    continue;
                }

                single_line_truncate(trimmed, 36)
            }
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            _ => continue,
        };

        parts.push(format!("{key}={rendered}"));

        if parts.len() >= 3 {
            break;
        }
    }

    if parts.is_empty() {
        return None;
    }

    Some(single_line_truncate(
        &parts.join(", "),
        MAX_TOOL_TITLE_DETAIL_CHARS,
    ))
}

fn format_pretty_json_bounded(value: &Value) -> Option<String> {
    let pretty = serde_json::to_string_pretty(value).ok()?;
    let trimmed = pretty.trim();

    if trimmed.is_empty() || trimmed == "{}" || trimmed == "[]" {
        return None;
    }

    Some(truncate_chars_bounded(trimmed, MAX_TOOL_INPUT_TEXT_CHARS))
}

fn single_line_truncate(raw: &str, max_chars: usize) -> String {
    let collapsed = collapse_whitespace_truncated(raw, max_chars.saturating_add(2));

    truncate_chars_bounded(&collapsed, max_chars)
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
                option_type: PermissionOptionType::AllowOnce,
                warning: None,
            },
            PermissionOption {
                option_id: "allow_always".to_string(),
                name: "Always allow".to_string(),
                option_type: PermissionOptionType::AllowAlways,
                warning: None,
            },
            PermissionOption {
                option_id: "reject_once".to_string(),
                name: "Deny".to_string(),
                option_type: PermissionOptionType::RejectOnce,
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
        let _ = nmd_storage::Database::open_in_memory_and_hydrate(|db| {
            let mut store = McpApprovalStore::load_from_db(db.read());

            assert!(!store.is_always_allowed("fastsh"));

            store.grant_always_allow("FastSh", 1234);

            assert!(store.is_always_allowed("fastsh"));
            assert!(store.is_always_allowed("FASTSH"));

            db.set_mcp_approvals(&store.to_persisted(), 1234)
                .expect("persist");

            let reloaded = McpApprovalStore::load_from_db(db.read());

            assert!(reloaded.is_always_allowed("fastsh"));
            assert_eq!(reloaded.list_approvals().len(), 1);
            assert_eq!(reloaded.list_approvals()[0].server_name, "FastSh");

            Ok(())
        })
        .expect("in-memory sqlite");
    }

    #[test]
    fn formats_mcp_shell_batch_and_generic_tool_displays() {
        let single_cmd = format_mcp_tool_display(
            "fastsh",
            Some("run"),
            Some(&json!({
                "ServerName": "fastsh",
                "ToolName": "run",
                "Arguments": { "cmd": "git status -s && git commit -m \"fix\"", "cwd": "C:\\Repo" }
            })),
        );

        assert_eq!(
            single_cmd.title,
            "fastsh/run: git status -s && git commit -m \"fix\""
        );
        assert_eq!(
            single_cmd.input_text.as_deref(),
            Some("git status -s && git commit -m \"fix\"")
        );

        let stringified_args = format_mcp_tool_display(
            "fastsh",
            Some("run"),
            Some(&json!({
                "ServerName": "fastsh",
                "ToolName": "run",
                "ArgumentsJson": "{\"cmd\":\"cargo test -p nmd_chat\"}"
            })),
        );

        assert_eq!(stringified_args.title, "fastsh/run: cargo test -p nmd_chat");
        assert_eq!(
            stringified_args.input_text.as_deref(),
            Some("cargo test -p nmd_chat")
        );

        let batch = format_mcp_tool_display(
            "fastsh",
            Some("run_batch"),
            Some(&json!({
                "cmds": ["rg -n foo crates/", "git diff --stat"]
            })),
        );

        assert_eq!(batch.title, "fastsh/run_batch: rg -n foo crates/ (+1 more)");
        assert_eq!(
            batch.input_text.as_deref(),
            Some("1. rg -n foo crates/\n2. git diff --stat")
        );

        let generic = format_mcp_tool_display(
            "renderdoc",
            Some("pick_pixel"),
            Some(&json!({ "event_id": 142, "x": 512, "y": 384 })),
        );

        assert_eq!(
            generic.title,
            "renderdoc/pick_pixel: event_id=142, x=512, y=384"
        );
        assert!(
            generic
                .input_text
                .as_deref()
                .is_some_and(|text| text.contains("\"event_id\": 142"))
        );

        let empty = format_mcp_tool_display("fastsh", Some("run"), Some(&json!({})));

        assert_eq!(empty.title, "fastsh/run");
        assert_eq!(empty.input_text, None);
    }

    #[test]
    fn approval_store_watch_channel_tracks_hydrate_grant_revoke_and_clear() {
        let mut store = McpApprovalStore::new();

        let rx = store.subscribe();

        assert!(rx.borrow().is_empty());

        store.replace_with_persisted(PersistedMcpApprovals {
            always_allowed_servers: vec![McpServerApproval {
                server_name: "fastsh".to_string(),
                approved_at_ms: 100,
            }],
        });

        assert_eq!(rx.borrow().len(), 1);
        assert_eq!(rx.borrow()[0].server_name, "fastsh");

        store.grant_always_allow("renderdoc", 200);

        assert_eq!(rx.borrow().len(), 2);

        assert!(store.revoke_always_allow("fastsh"));
        assert_eq!(rx.borrow().len(), 1);
        assert_eq!(rx.borrow()[0].server_name, "renderdoc");

        assert!(store.clear_all());
        assert!(rx.borrow().is_empty());
    }
}
