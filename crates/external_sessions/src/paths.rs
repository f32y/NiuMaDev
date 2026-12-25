pub use nmd_platform::path::normalize_path_for_compare;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDateTime};
use nmd_agent_spi::drivers::driver_for_kind;
use nmd_agent_spi::mcp_approvals::{
    extract_mcp_target_from_tool_and_input, extract_shell_command_input, format_mcp_tool_display,
};
use nmd_agent_spi::normalize_common::{
    classify_common_tool_name, extract_tool_locations_from_object,
};
use nmd_base::format::{collapse_whitespace_truncated, truncate_chars_ascii_ellipsis};
use nmd_base::id::{ExternalChatId, ProviderId};
use nmd_base::path::{is_windows_drive_path, parse_file_uri_to_local_path};
use nmd_platform::path::{resolve_home_dir, resolve_home_dir_from_lookup};
use nmd_protocol::chat::{ToolCallType, ToolLocation};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::workspace::ExternalChatSource;
use nmd_storage::provider::{ProviderConfig, ProviderOptions};
use nmd_storage::records::WorkspaceConfig;
use serde_json::Value;

use super::jsonl::FileWatermark;

/// Summary extracted from a local external session file for caching and listing.
#[derive(Clone, Debug)]
pub struct ParsedExternalSummary {
    pub source: ExternalChatSource,
    pub provider_type: ProviderType,
    pub external_chat_id: ExternalChatId,
    pub file_path: String,
    pub watermark: FileWatermark,
    pub cwd: Option<String>,
    pub title: String,
    pub preview_snippet: Option<String>,
    pub model: Option<String>,
    pub git_branch: Option<String>,
    pub message_count: u64,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub skipped: bool,
}

/// Disk root directory discovered from default paths or provider-specific config overrides.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedScanRoot {
    pub path: PathBuf,
    pub provider_ids: Vec<ProviderId>,
}

/// Optional test/sandbox override for user home directories during external session scans.
#[derive(Clone, Debug, Default)]
pub struct ExternalScanRootsOverride {
    pub claude_dirs: Option<Vec<PathBuf>>,
    pub codex_dirs: Option<Vec<PathBuf>>,
    pub antigravity_dirs: Option<Vec<PathBuf>>,
}

pub fn default_home_dir() -> Option<PathBuf> {
    resolve_home_dir()
}

/// Returns true when `candidate_cwd` matches `workspace.root_path` or any `additional_dirs`
/// (exact directory or nested subdirectory).
pub fn is_path_in_workspace(candidate_cwd: Option<&str>, workspace: &WorkspaceConfig) -> bool {
    let Some(raw) = candidate_cwd else {
        return false;
    };

    let candidate = normalize_path_for_compare(raw);

    if candidate.is_empty() {
        return false;
    }

    let mut roots = Vec::with_capacity(1 + workspace.additional_dirs.len());
    roots.push(workspace.root_path.as_str());

    for dir in &workspace.additional_dirs {
        roots.push(dir.as_str());
    }

    for root in roots {
        let base = normalize_path_for_compare(root);

        if base.is_empty() {
            continue;
        }
        if candidate == base {
            return true;
        }

        let prefix = if base.ends_with('/') {
            base
        } else {
            format!("{base}/")
        };

        if candidate.starts_with(&prefix) {
            return true;
        }
    }

    false
}

/// Converts a `file://` URI into a local filesystem path, handling Windows drive letters
/// and percent-encoded UTF-8 sequences.
pub fn file_uri_to_local_path(uri: &str) -> Option<String> {
    let decoded = parse_file_uri_to_local_path(uri)?;
    if cfg!(windows) && is_windows_drive_path(&decoded) {
        return Some(decoded.replace('/', "\\"));
    }
    Some(decoded)
}

fn provider_env_value<'a>(provider: &'a ProviderConfig, key: &str) -> Option<&'a str> {
    provider.env.iter().find_map(|entry| {
        if entry.enabled && entry.name.eq_ignore_ascii_case(key) {
            let trimmed = entry.value.trim();
            (!trimmed.is_empty()).then_some(trimmed)
        } else {
            None
        }
    })
}

fn push_root(
    map: &mut HashMap<String, usize>,
    roots: &mut Vec<ResolvedScanRoot>,
    path: PathBuf,
    provider_id: Option<&ProviderId>,
) {
    let key = normalize_path_for_compare(&path.to_string_lossy());

    if key.is_empty() {
        return;
    }
    if let Some(&existing_idx) = map.get(&key) {
        if let Some(pid) = provider_id
            && !roots[existing_idx].provider_ids.contains(pid)
        {
            roots[existing_idx].provider_ids.push(pid.clone());
        }

        return;
    }

    let mut provider_ids = Vec::new();

    if let Some(pid) = provider_id {
        provider_ids.push(pid.clone());
    }

    map.insert(key, roots.len());

    roots.push(ResolvedScanRoot { path, provider_ids });
}

fn resolve_provider_scan_roots(
    kind: ProviderType,
    providers: &[ProviderConfig],
    custom_override: Option<&[PathBuf]>,
) -> Vec<ResolvedScanRoot> {
    if let Some(custom) = custom_override {
        return custom
            .iter()
            .cloned()
            .map(|path| ResolvedScanRoot {
                path,
                provider_ids: providers
                    .iter()
                    .filter(|p| p.ty() == kind)
                    .map(|p| p.id.clone())
                    .collect(),
            })
            .collect();
    }

    let driver = driver_for_kind(kind);
    let default_dir = driver.resolve_default_home_dir();
    let mut map = HashMap::new();
    let mut roots = Vec::new();

    for provider in providers {
        if provider.ty() == kind
            && let Some(dir) = driver.resolve_provider_home_dir(provider, default_dir.as_deref())
        {
            push_root(&mut map, &mut roots, dir, Some(&provider.id));
        }
    }

    if let Some(dir) = default_dir {
        push_root(&mut map, &mut roots, dir, None);
    }

    roots
}

/// Resolves all unique Claude Code configuration directories across configured providers
/// and default environment locations.
pub fn resolve_claude_scan_roots(
    providers: &[ProviderConfig],
    overrides: Option<&ExternalScanRootsOverride>,
) -> Vec<ResolvedScanRoot> {
    resolve_provider_scan_roots(
        ProviderType::Claude,
        providers,
        overrides.and_then(|o| o.claude_dirs.as_deref()),
    )
}

/// Resolves all unique Codex home directories across configured providers and defaults.
pub fn resolve_codex_scan_roots(
    providers: &[ProviderConfig],
    overrides: Option<&ExternalScanRootsOverride>,
) -> Vec<ResolvedScanRoot> {
    resolve_provider_scan_roots(
        ProviderType::Codex,
        providers,
        overrides.and_then(|o| o.codex_dirs.as_deref()),
    )
}

/// Resolves all unique Antigravity CLI and Desktop state directories across configured providers
/// and default environment locations.
pub fn resolve_antigravity_scan_roots(
    providers: &[ProviderConfig],
    overrides: Option<&ExternalScanRootsOverride>,
) -> Vec<ResolvedScanRoot> {
    if let Some(custom) = overrides.and_then(|o| o.antigravity_dirs.as_ref()) {
        return custom
            .iter()
            .cloned()
            .map(|path| ResolvedScanRoot {
                path,
                provider_ids: providers
                    .iter()
                    .filter(|p| matches!(p.options, ProviderOptions::Antigravity(_)))
                    .map(|p| p.id.clone())
                    .collect(),
            })
            .collect();
    }

    let mut map = HashMap::new();
    let mut roots = Vec::new();
    let default_home = default_home_dir();

    let push_ag_home = |map: &mut HashMap<String, usize>,
                        roots: &mut Vec<ResolvedScanRoot>,
                        home: &Path,
                        provider_id: Option<&ProviderId>| {
        let gemini_dir = home.join(".gemini");
        push_root(map, roots, gemini_dir.join("antigravity-cli"), provider_id);
        push_root(map, roots, gemini_dir.join("antigravity"), provider_id);
    };

    for provider in providers {
        if matches!(provider.options, ProviderOptions::Antigravity(_)) {
            let env_home = resolve_home_dir_from_lookup(|key| {
                provider_env_value(provider, key).map(str::to_string)
            });
            let home = env_home.or_else(|| default_home.clone());

            if let Some(home_dir) = home {
                push_ag_home(&mut map, &mut roots, &home_dir, Some(&provider.id));
            }
        }
    }

    if let Some(home_dir) = default_home {
        push_ag_home(&mut map, &mut roots, &home_dir, None);
    }

    roots
}

/// Collapses whitespace into a single line and truncates to `max_chars` characters.
pub fn single_line_truncate(raw: &str, max_chars: usize) -> String {
    collapse_whitespace_truncated(raw, max_chars)
}

/// Truncates text to at most `max_chars` Unicode scalar values, preserving valid UTF-8 boundaries.
pub fn truncate_chars(raw: &str, max_chars: usize) -> String {
    truncate_chars_ascii_ellipsis(raw, max_chars)
}

/// Parses an ISO-8601 / RFC-3339 timestamp string or numeric epoch value into epoch milliseconds.
pub fn parse_timestamp_ms(value: &Value) -> Option<u64> {
    if let Some(num) = value.as_u64() {
        return Some(normalize_epoch_ms(num));
    }
    if let Some(num) = value.as_i64()
        && num > 0
    {
        return Some(normalize_epoch_ms(num as u64));
    }
    if let Some(num) = value.as_f64()
        && num.is_finite()
        && num > 0.0
    {
        return Some(normalize_epoch_ms(num as u64));
    }

    let raw = value.as_str()?.trim();

    if raw.is_empty() {
        return None;
    }
    if let Ok(num) = raw.parse::<u64>() {
        return Some(normalize_epoch_ms(num));
    }

    parse_rfc3339_ms(raw)
}

fn normalize_epoch_ms(raw: u64) -> u64 {
    if raw < 10_000_000_000 {
        raw.saturating_mul(1_000)
    } else if raw > 10_000_000_000_000_000 {
        raw / 1_000_000
    } else if raw > 10_000_000_000_000 {
        raw / 1_000
    } else {
        raw
    }
}

/// Parses an RFC-3339 (or UTC naive ISO-8601) timestamp string into epoch milliseconds.
pub fn parse_rfc3339_ms(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();

    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return u64::try_from(dt.timestamp_millis()).ok();
    }

    // Handle compact `+HHMM` / `-HHMM` offsets accepted by some external logs.
    if let Ok(dt) = DateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S%.f%z") {
        return u64::try_from(dt.timestamp_millis()).ok();
    }

    // Treat timezone-less timestamps as UTC.
    let naive = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S%.f"))
        .ok()?;

    u64::try_from(naive.and_utc().timestamp_millis()).ok()
}

/// Classifies a tool name into `ToolCallType` and builds a concise human-readable title.
pub fn infer_tool_kind_and_title(name: &str, input: Option<&Value>) -> (ToolCallType, String) {
    let lower = name.trim().to_ascii_lowercase();

    let ty = classify_common_tool_name(&lower).unwrap_or_else(|| {
        if lower.contains("think") || lower.contains("reason") {
            ToolCallType::Think
        } else {
            ToolCallType::Other
        }
    });

    if let Some(target) = extract_mcp_target_from_tool_and_input(name, input) {
        let formatted =
            format_mcp_tool_display(&target.server_name, target.tool_name.as_deref(), input);

        let title = if formatted.title.is_empty() {
            name.to_string()
        } else {
            formatted.title
        };

        return (ty, single_line_truncate(&title, 120));
    }

    let detail = input.and_then(extract_tool_title_detail);

    let title = match detail {
        Some(detail) if !detail.is_empty() => format!("{name} {detail}"),
        _ => name.to_string(),
    };

    (ty, single_line_truncate(&title, 120))
}

/// Extracts expandable command or MCP argument text from structured tool call input JSON.
pub fn extract_tool_input_text(name: &str, input: Option<&Value>) -> Option<String> {
    if let Some(target) = extract_mcp_target_from_tool_and_input(name, input) {
        return format_mcp_tool_display(&target.server_name, target.tool_name.as_deref(), input)
            .input_text;
    }

    let lower = name.trim().to_ascii_lowercase();

    if matches!(
        lower.as_str(),
        "bash" | "shell" | "shell_command" | "exec_command" | "run_command" | "execute" | "pwsh"
    ) {
        return extract_shell_command_input(input);
    }

    None
}

fn extract_tool_title_detail(input: &Value) -> Option<String> {
    let obj = input.as_object()?;

    for key in [
        "file_path",
        "path",
        "AbsolutePath",
        "TargetFile",
        "command",
        "CommandLine",
        "cmd",
        "pattern",
        "Query",
        "query",
        "url",
        "Url",
    ] {
        if let Some(val) = obj.get(key).and_then(Value::as_str) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(single_line_truncate(trimmed, 80));
            }
        }
    }

    None
}

/// Extracts file paths and optional line numbers from structured tool call input JSON.
pub fn extract_tool_locations(input: Option<&Value>) -> Vec<ToolLocation> {
    let Some(obj) = input.and_then(Value::as_object) else {
        return Vec::new();
    };

    extract_tool_locations_from_object(
        obj,
        &[
            "file_path",
            "path",
            "AbsolutePath",
            "TargetFile",
            "SearchPath",
            "DirectoryPath",
        ],
        &["line", "StartLine"],
        true,
    )
}

/// Returns the filename stem of `path` as a fallback identifier.
pub fn file_stem_lossy(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default()
}
