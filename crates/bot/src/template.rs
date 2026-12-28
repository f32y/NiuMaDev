//! Single-pass `{{var.path}}` template renderer for Fan-out target prompts, report paths,
//! and Fan-in summary prompts.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use nmd_base::path::join_lexical_path;
use nmd_platform::path::expand_leading_tilde;
use nmd_protocol::bot::{BotPipelineTarget, BotScriptItem};
use serde_json::{Map, Value};

use crate::error::{BotError, BotResult};

/// Rendered template text together with any placeholder keys that could not be resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TemplateRenderOutput {
    pub text: String,
    pub unresolved: Vec<String>,
}

impl TemplateRenderOutput {
    pub fn has_unresolved(&self) -> bool {
        !self.unresolved.is_empty()
    }
}

/// Per-target outcome exposed to Fan-in summary templates as `{{target.<id>.*}}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SummaryTargetValues<'a> {
    pub target_id: &'a str,
    pub target_name: &'a str,
    pub status: &'a str,
    pub report_path: Option<&'a str>,
    pub report: &'a str,
}

/// Borrowed variable bindings for single-pass `{{...}}` template interpolation.
#[derive(Clone, Debug, Default)]
pub struct TemplateContext<'a> {
    pub item: Option<&'a BotScriptItem>,
    pub target: Option<&'a BotPipelineTarget>,
    pub root: Option<&'a str>,
    pub cwd: Option<&'a str>,
    pub scratch_dir: Option<&'a str>,
    pub automation_id: Option<&'a str>,
    pub automation_name: Option<&'a str>,
    pub run_id: Option<&'a str>,
    pub results_markdown: Option<&'a str>,
    pub script_errors: Option<&'a str>,
    pub summary_targets: HashMap<String, SummaryTargetValues<'a>>,
}

/// Computes the default `.scratch` path inside `cwd` while preserving `cwd`'s path separators.
pub fn default_scratch_dir_for_cwd(cwd: &str) -> String {
    join_lexical_path(cwd, ".scratch")
}

/// Resolves a rendered report path against `base_dir` when relative, expanding `~/`.
pub fn resolve_report_path(rendered: &str, base_dir: &Path) -> PathBuf {
    let trimmed = rendered.trim();
    let candidate = expand_leading_tilde(trimmed);

    if candidate.is_absolute() {
        candidate
    } else {
        base_dir.join(candidate)
    }
}

/// Renders `template` in a single forward pass so substituted values containing `{{...}}`
/// cannot trigger recursive re-interpolation. Unknown placeholders remain verbatim in `text`
/// and are collected in `unresolved`.
pub fn render_template(template: &str, ctx: &TemplateContext<'_>) -> TemplateRenderOutput {
    let mut out = String::with_capacity(template.len());
    let mut unresolved: Vec<String> = Vec::new();
    let mut rest = template;

    while let Some(open_idx) = rest.find("{{") {
        out.push_str(&rest[..open_idx]);
        let after_open = &rest[open_idx + 2..];

        // For runs of three or more opening braces (such as `{{{item.key}}}`), emit one literal
        // `{` and keep scanning so the innermost `{{...}}` placeholder still resolves.
        if after_open.starts_with('{') {
            out.push('{');
            rest = &rest[open_idx + 1..];
            continue;
        }

        let Some(close_idx) = after_open.find("}}") else {
            out.push_str(&rest[open_idx..]);
            rest = "";
            break;
        };

        let inner = &after_open[..close_idx];

        // If another `{{` appears before `}}` (for example `{{foo {{item.key}}`), emit up to the
        // nested `{{` as literal text and re-sync on the inner opener.
        if let Some(nested_open) = inner.find("{{") {
            out.push_str(&rest[open_idx..open_idx + 2 + nested_open]);
            rest = &after_open[nested_open..];
            continue;
        }

        let token = inner.trim();

        if !is_valid_placeholder_key(token) {
            out.push_str(&rest[open_idx..open_idx + 2 + close_idx + 2]);
            rest = &after_open[close_idx + 2..];
            continue;
        }

        if let Some(replacement) = resolve_placeholder(token, ctx) {
            out.push_str(&replacement);
        } else {
            out.push_str(&rest[open_idx..open_idx + 2 + close_idx + 2]);

            if !unresolved.iter().any(|existing| existing == token) {
                unresolved.push(token.to_string());
            }
        }

        rest = &after_open[close_idx + 2..];
    }

    out.push_str(rest);

    TemplateRenderOutput {
        text: out,
        unresolved,
    }
}

/// Renders `template` and fails with `BotError::InvalidInput` if any placeholder is unresolved.
pub fn render_template_strict(template: &str, ctx: &TemplateContext<'_>) -> BotResult<String> {
    let rendered = render_template(template, ctx);

    if rendered.has_unresolved() {
        return Err(BotError::InvalidInput(format!(
            "Unresolved template placeholder(s): {}",
            rendered.unresolved.join(", ")
        )));
    }

    Ok(rendered.text)
}

fn is_valid_placeholder_key(token: &str) -> bool {
    !token.is_empty()
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        && !token.starts_with('.')
        && !token.ends_with('.')
        && !token.contains("..")
}

fn resolve_placeholder(key: &str, ctx: &TemplateContext<'_>) -> Option<String> {
    match key {
        "root" => return ctx.root.map(str::to_string),
        "cwd" => return ctx.cwd.map(str::to_string),
        "scratch_dir" => return ctx.scratch_dir.map(str::to_string),
        "results" => return ctx.results_markdown.map(str::to_string),
        "script_errors" => return ctx.script_errors.map(str::to_string),
        "automation.id" => return ctx.automation_id.map(str::to_string),
        "automation.name" => return ctx.automation_name.map(str::to_string),
        "run.id" => return ctx.run_id.map(str::to_string),
        _ => {}
    }

    if let Some(field_path) = key.strip_prefix("item.") {
        return resolve_item_field(ctx.item?, field_path);
    }

    if let Some(target_path) = key.strip_prefix("target.") {
        return resolve_target_field(ctx, target_path);
    }

    None
}

fn resolve_item_field(item: &BotScriptItem, path: &str) -> Option<String> {
    match path {
        "key" => Some(item.key.clone()),
        "json" => serde_json::to_string(item).ok(),
        nested => resolve_json_path(&item.fields, nested).map(format_json_value),
    }
}

fn resolve_target_field(ctx: &TemplateContext<'_>, path: &str) -> Option<String> {
    if let Some(target) = ctx.target {
        match path {
            "id" => return Some(target.id.clone()),
            "name" => return Some(target.name.clone()),
            "provider_id" => return Some(target.provider_id.as_str().to_string()),
            "model" => return Some(target.model_override.clone().unwrap_or_default()),
            "thought_level" => {
                return Some(target.thought_level_override.clone().unwrap_or_default());
            }
            _ => {}
        }
    }

    let (target_id, field) = path.split_once('.')?;

    let entry = ctx.summary_targets.get(target_id).or_else(|| {
        ctx.summary_targets
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(target_id))
            .map(|(_, value)| value)
    })?;

    match field {
        "id" => Some(entry.target_id.to_string()),
        "name" => Some(entry.target_name.to_string()),
        "status" => Some(entry.status.to_string()),
        "report_path" => Some(entry.report_path.unwrap_or("").to_string()),
        "report" => Some(entry.report.to_string()),
        _ => None,
    }
}

fn resolve_json_path<'a>(fields: &'a Map<String, Value>, path: &str) -> Option<&'a Value> {
    let mut segments = path.split('.');
    let first = segments.next()?;
    let mut current = fields.get(first)?;

    for segment in segments {
        current = current.as_object()?.get(segment)?;
    }

    Some(current)
}

fn format_json_value(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(num) => num.to_string(),
        Value::String(text) => text.clone(),
        Value::Array(items) => {
            if items
                .iter()
                .all(|item| matches!(item, Value::String(_) | Value::Number(_) | Value::Bool(_)))
            {
                items
                    .iter()
                    .map(format_json_value)
                    .collect::<Vec<_>>()
                    .join(", ")
            } else {
                serde_json::to_string(items).unwrap_or_default()
            }
        }
        Value::Object(_) => serde_json::to_string(value).unwrap_or_default(),
    }
}
