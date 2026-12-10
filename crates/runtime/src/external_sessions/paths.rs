use std::collections::{BTreeMap, HashMap};
use std::env;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use nmd_protocol::chat::{ToolCallKind, ToolLocation};
use nmd_protocol::id::{ExternalChatId, ProviderId};
use nmd_protocol::path::{
    is_windows_drive_path, normalize_local_path, parse_file_uri_to_local_path,
    strip_windows_drive_leading_slash,
};
use nmd_protocol::provider::{ProviderConfig, ProviderKind, ProviderOptions};
use nmd_protocol::workspace::{ExternalChatSource, WorkspaceConfig};
use serde_json::Value;

use super::jsonl::FileWatermark;
use crate::mcp_approvals::{
    extract_mcp_target_from_tool_and_input, extract_shell_command_input, format_mcp_tool_display,
};

/// Summary extracted from a local external session file for caching and listing.
#[derive(Clone, Debug)]
pub struct ParsedExternalSummary {
    pub source: ExternalChatSource,
    pub provider_kind: ProviderKind,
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

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

pub fn default_home_dir() -> Option<PathBuf> {
    if let Ok(home) = env::var("HOME")
        && !home.trim().is_empty()
    {
        return Some(PathBuf::from(home.trim()));
    }

    if let Ok(profile) = env::var("USERPROFILE")
        && !profile.trim().is_empty()
    {
        return Some(PathBuf::from(profile.trim()));
    }

    None
}

/// Normalizes a filesystem path for cross-platform comparison.
pub fn normalize_path_for_compare(raw: &str) -> String {
    let trimmed = raw.trim();

    if trimmed.is_empty() {
        return String::new();
    }

    let stripped = trimmed
        .strip_prefix(r"\\?\UNC\")
        .map(|rest| format!(r"\\{rest}"))
        .or_else(|| trimmed.strip_prefix(r"\\?\").map(str::to_string))
        .unwrap_or_else(|| trimmed.to_string());

    let mut normalized = strip_windows_drive_leading_slash(&stripped).replace('\\', "/");

    while normalized.len() > 1 && normalized.ends_with('/') {
        let bytes = normalized.as_bytes();

        if bytes.len() == 3 && bytes[1] == b':' && bytes[2] == b'/' {
            break;
        }

        normalized.pop();
    }

    if cfg!(windows) {
        normalized.make_ascii_lowercase();
    }

    normalized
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

/// Resolves all unique Claude Code configuration directories across configured providers
/// and default environment locations.
pub fn resolve_claude_scan_roots(
    providers: &[ProviderConfig],
    overrides: Option<&ExternalScanRootsOverride>,
) -> Vec<ResolvedScanRoot> {
    if let Some(custom) = overrides.and_then(|o| o.claude_dirs.as_ref()) {
        return custom
            .iter()
            .cloned()
            .map(|path| ResolvedScanRoot {
                path,
                provider_ids: providers
                    .iter()
                    .filter(|p| matches!(p.options, ProviderOptions::Claude(_)))
                    .map(|p| p.id.clone())
                    .collect(),
            })
            .collect();
    }

    let mut map = HashMap::new();
    let mut roots = Vec::new();

    let default_dir = env::var("CLAUDE_CONFIG_DIR")
        .ok()
        .map(|val| val.trim().to_string())
        .filter(|val| !val.is_empty())
        .map(PathBuf::from)
        .or_else(|| default_home_dir().map(|home| home.join(".claude")));

    for provider in providers {
        if let ProviderOptions::Claude(opts) = &provider.options {
            let candidate = (!opts.config_dir.trim().is_empty())
                .then(|| PathBuf::from(opts.config_dir.trim()))
                .or_else(|| provider_env_value(provider, "CLAUDE_CONFIG_DIR").map(PathBuf::from))
                .or_else(|| default_dir.clone());

            if let Some(dir) = candidate {
                push_root(&mut map, &mut roots, dir, Some(&provider.id));
            }
        }
    }

    if let Some(dir) = default_dir {
        push_root(&mut map, &mut roots, dir, None);
    }

    roots
}

/// Resolves all unique Codex home directories across configured providers and defaults.
pub fn resolve_codex_scan_roots(
    providers: &[ProviderConfig],
    overrides: Option<&ExternalScanRootsOverride>,
) -> Vec<ResolvedScanRoot> {
    if let Some(custom) = overrides.and_then(|o| o.codex_dirs.as_ref()) {
        return custom
            .iter()
            .cloned()
            .map(|path| ResolvedScanRoot {
                path,
                provider_ids: providers
                    .iter()
                    .filter(|p| matches!(p.options, ProviderOptions::Codex(_)))
                    .map(|p| p.id.clone())
                    .collect(),
            })
            .collect();
    }

    let mut map = HashMap::new();
    let mut roots = Vec::new();

    let default_dir = env::var("CODEX_HOME")
        .ok()
        .map(|val| val.trim().to_string())
        .filter(|val| !val.is_empty())
        .map(PathBuf::from)
        .or_else(|| default_home_dir().map(|home| home.join(".codex")));

    for provider in providers {
        if let ProviderOptions::Codex(opts) = &provider.options {
            let candidate = (!opts.home_path.trim().is_empty())
                .then(|| PathBuf::from(opts.home_path.trim()))
                .or_else(|| provider_env_value(provider, "CODEX_HOME").map(PathBuf::from))
                .or_else(|| default_dir.clone());

            if let Some(dir) = candidate {
                push_root(&mut map, &mut roots, dir, Some(&provider.id));
            }
        }
    }

    if let Some(dir) = default_dir {
        push_root(&mut map, &mut roots, dir, None);
    }

    roots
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
            let env_home = provider_env_value(provider, "HOME")
                .or_else(|| provider_env_value(provider, "USERPROFILE"))
                .map(PathBuf::from);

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
    let mut out = String::new();
    let mut prev_ws = false;
    let mut count = 0usize;

    for ch in raw.trim().chars() {
        if ch.is_whitespace() {
            if !prev_ws && !out.is_empty() {
                if count >= max_chars {
                    break;
                }

                out.push(' ');

                count += 1;
                prev_ws = true;
            }
        } else {
            if count >= max_chars {
                break;
            }

            out.push(ch);

            count += 1;
            prev_ws = false;
        }
    }

    out.trim_end().to_string()
}

/// Truncates text to at most `max_chars` Unicode scalar values, preserving valid UTF-8 boundaries.
pub fn truncate_chars(raw: &str, max_chars: usize) -> String {
    if raw.chars().count() <= max_chars {
        return raw.to_string();
    }

    let mut truncated: String = raw.chars().take(max_chars).collect();

    truncated.push_str("...");

    truncated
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

/// Lightweight RFC-3339 timestamp parser (`YYYY-MM-DDTHH:MM:SS(.frac)?(Z|±HH:MM)`).
pub fn parse_rfc3339_ms(raw: &str) -> Option<u64> {
    let bytes = raw.as_bytes();

    if bytes.len() < 19 {
        return None;
    }

    let year: i64 = raw.get(0..4)?.parse().ok()?;
    let month: i64 = raw.get(5..7)?.parse().ok()?;
    let day: i64 = raw.get(8..10)?.parse().ok()?;
    let hour: i64 = raw.get(11..13)?.parse().ok()?;
    let minute: i64 = raw.get(14..16)?.parse().ok()?;
    let second: i64 = raw.get(17..19)?.parse().ok()?;

    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }

    let mut rest = raw.get(19..)?;
    let mut millis: i64 = 0;

    if let Some(after_dot) = rest.strip_prefix('.') {
        let frac_len = after_dot.bytes().take_while(u8::is_ascii_digit).count();

        let frac_str = &after_dot[..frac_len];

        if !frac_str.is_empty() {
            let mut scaled = String::with_capacity(3);

            for ch in frac_str.chars().take(3) {
                scaled.push(ch);
            }

            while scaled.len() < 3 {
                scaled.push('0');
            }

            millis = scaled.parse().ok()?;
        }

        rest = &after_dot[frac_len..];
    }

    let offset_seconds: i64 = if rest.is_empty() || rest == "Z" || rest == "z" {
        0
    } else {
        let sign = match rest.as_bytes().first()? {
            b'+' => 1,
            b'-' => -1,
            _ => return None,
        };

        let tz = &rest[1..];

        let (tz_h, tz_m): (i64, i64) = if let Some((h, m)) = tz.split_once(':') {
            (h.parse().ok()?, m.parse().ok()?)
        } else if tz.len() == 4 {
            (tz[0..2].parse().ok()?, tz[2..4].parse().ok()?)
        } else {
            return None;
        };

        sign * (tz_h * 3600 + tz_m * 60)
    };

    let days = days_from_civil(year, month, day);
    let secs = days * 86_400 + hour * 3_600 + minute * 60 + second - offset_seconds;
    let total_ms = secs * 1_000 + millis;

    u64::try_from(total_ms).ok()
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;

    era * 146_097 + doe - 719_468
}

/// Classifies a tool name into `ToolCallKind` and builds a concise human-readable title.
pub fn infer_tool_kind_and_title(name: &str, input: Option<&Value>) -> (ToolCallKind, String) {
    let lower = name.trim().to_ascii_lowercase();

    let kind = if matches!(
        lower.as_str(),
        "read" | "read_file" | "view_file" | "view_file_outline" | "view_code_item"
    ) {
        ToolCallKind::Read
    } else if matches!(
        lower.as_str(),
        "edit"
            | "write"
            | "write_file"
            | "edit_file"
            | "multiedit"
            | "notebookedit"
            | "replace_file_content"
            | "multi_replace_file_content"
            | "write_to_file"
            | "apply_patch"
    ) {
        ToolCallKind::Edit
    } else if matches!(lower.as_str(), "delete" | "delete_file" | "remove_file") {
        ToolCallKind::Delete
    } else if matches!(
        lower.as_str(),
        "glob" | "grep" | "grep_search" | "find_by_name" | "list_dir" | "search"
    ) {
        ToolCallKind::Search
    } else if matches!(
        lower.as_str(),
        "bash"
            | "shell"
            | "shell_command"
            | "exec_command"
            | "run_command"
            | "execute"
            | "command_status"
    ) {
        ToolCallKind::Execute
    } else if matches!(
        lower.as_str(),
        "websearch" | "webfetch" | "search_web" | "read_url_content" | "fetch"
    ) {
        ToolCallKind::Fetch
    } else if lower.contains("think") || lower.contains("reason") {
        ToolCallKind::Think
    } else {
        ToolCallKind::Other
    };

    if let Some(target) = extract_mcp_target_from_tool_and_input(name, input) {
        let formatted =
            format_mcp_tool_display(&target.server_name, target.tool_name.as_deref(), input);

        let title = if formatted.title.is_empty() {
            name.to_string()
        } else {
            formatted.title
        };

        return (kind, single_line_truncate(&title, 120));
    }

    let detail = input.and_then(extract_tool_title_detail);

    let title = match detail {
        Some(detail) if !detail.is_empty() => format!("{name} {detail}"),
        _ => name.to_string(),
    };

    (kind, single_line_truncate(&title, 120))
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

    let mut seen = BTreeMap::new();

    for key in [
        "file_path",
        "path",
        "AbsolutePath",
        "TargetFile",
        "SearchPath",
        "DirectoryPath",
    ] {
        if let Some(path) = obj.get(key).and_then(Value::as_str) {
            let normalized = normalize_local_path(path);

            if !normalized.is_empty() {
                let line = obj
                    .get("line")
                    .or_else(|| obj.get("StartLine"))
                    .and_then(Value::as_u64)
                    .and_then(|val| u32::try_from(val).ok());

                seen.entry(normalized).or_insert(line);
            }
        }
    }

    seen.into_iter()
        .map(|(path, line)| ToolLocation { path, line })
        .collect()
}

/// Returns the filename stem of `path` as a fallback identifier.
pub fn file_stem_lossy(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default()
}
