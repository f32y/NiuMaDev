//! Codex skills normalization, prompt-to-Codex input mapping, and MCP server config mapping.

use std::collections::{HashMap, HashSet};

use nmd_protocol::chat::SlashCommand;
use nmd_storage::mcp::{McpServerConfig, McpTransportConfig};
use serde_json::{Map, Value, json};

use crate::agent_client::PromptSubmission;

pub fn normalize_codex_skills(response: &Value) -> Vec<SlashCommand> {
    let mut skills = Vec::new();
    let mut seen = HashSet::new();

    let mut push_skill_entry = |item: &Value| {
        let Some(obj) = item.as_object() else {
            return;
        };

        if obj.get("enabled").and_then(Value::as_bool) == Some(false) {
            return;
        }

        let Some(raw_name) = obj.get("name").and_then(Value::as_str) else {
            return;
        };

        let name = raw_name.trim().trim_start_matches(['/', '$']).trim();

        if name.is_empty() {
            return;
        }

        let key = name.to_ascii_lowercase();

        if !seen.insert(key) {
            return;
        }

        let description = obj
            .get("shortDescription")
            .or_else(|| obj.get("short_description"))
            .or_else(|| {
                obj.get("interface").and_then(|iface| {
                    iface
                        .get("shortDescription")
                        .or_else(|| iface.get("short_description"))
                })
            })
            .or_else(|| obj.get("description"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();

        let path = obj
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .map(str::to_string);

        skills.push(SlashCommand::skill(name, description, path));
    };

    if let Some(entries) = response.get("data").and_then(Value::as_array) {
        for entry in entries {
            if let Some(entry_skills) = entry.get("skills").and_then(Value::as_array) {
                for item in entry_skills {
                    push_skill_entry(item);
                }
            }
        }
    } else if let Some(direct_skills) = response.get("skills").and_then(Value::as_array) {
        for item in direct_skills {
            push_skill_entry(item);
        }
    }

    skills
}

fn is_valid_codex_skill_boundary(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '(' | '[' | '{' | '"' | '\'' | ':' | ',' | '，' | '、' | '（' | '：'
        )
}

fn lookup_codex_skill<'a>(
    raw_token: &str,
    skills_by_name: &'a HashMap<String, SlashCommand>,
) -> Option<&'a SlashCommand> {
    if raw_token.is_empty() {
        return None;
    }

    let direct_key = raw_token.to_ascii_lowercase();

    if let Some(skill) = skills_by_name.get(&direct_key) {
        return Some(skill);
    }

    let trimmed = raw_token.trim_end_matches(|ch: char| {
        matches!(
            ch,
            ',' | '.'
                | ';'
                | ':'
                | ')'
                | ']'
                | '}'
                | '?'
                | '!'
                | '"'
                | '\''
                | '，'
                | '。'
                | '、'
                | '）'
                | '：'
                | '；'
                | '！'
                | '？'
        )
    });

    if trimmed.is_empty() || trimmed.len() == raw_token.len() {
        return None;
    }

    skills_by_name.get(&trimmed.to_ascii_lowercase())
}

fn push_codex_skill_input(
    skill: &SlashCommand,
    seen: &mut HashSet<String>,
    skill_inputs: &mut Vec<Value>,
) {
    let Some(path) = skill
        .path
        .as_deref()
        .map(str::trim)
        .filter(|val| !val.is_empty())
    else {
        return;
    };

    let dedupe_key = format!("{}::{}", skill.name.to_ascii_lowercase(), path);

    if seen.insert(dedupe_key) {
        skill_inputs.push(json!({
            "type": "skill",
            "name": skill.name,
            "path": path,
        }));
    }
}

pub fn extract_codex_skill_inputs(
    text: &str,
    skills_by_name: &HashMap<String, SlashCommand>,
) -> (String, Vec<Value>) {
    if text.is_empty() || skills_by_name.is_empty() {
        return (text.to_string(), Vec::new());
    }

    let mut normalized_text = text.to_string();
    let mut skill_inputs = Vec::new();
    let mut seen = HashSet::new();

    // Normalize a manually typed leading `/skill-name` to `$skill-name` so Codex activates it.
    let leading_ws = normalized_text.len() - normalized_text.trim_start_matches([' ', '\t']).len();
    let trimmed_start = &normalized_text[leading_ws..];

    if let Some(after_slash) = trimmed_start.strip_prefix('/') {
        let token_len = after_slash
            .find(char::is_whitespace)
            .unwrap_or(after_slash.len());

        let token = &after_slash[..token_len];

        if let Some(skill) = lookup_codex_skill(token, skills_by_name) {
            normalized_text.replace_range(leading_ws..leading_ws + 1, "$");

            push_codex_skill_input(skill, &mut seen, &mut skill_inputs);
        }
    }

    let mut search_from = 0usize;

    while let Some(rel_idx) = normalized_text[search_from..].find('$') {
        let dollar_idx = search_from + rel_idx;
        let after_dollar = &normalized_text[dollar_idx + 1..];

        let boundary_ok = dollar_idx == 0
            || normalized_text[..dollar_idx]
                .chars()
                .next_back()
                .is_some_and(is_valid_codex_skill_boundary);

        if boundary_ok && !after_dollar.is_empty() {
            let token_len = after_dollar
                .find(char::is_whitespace)
                .unwrap_or(after_dollar.len());

            let raw_token = &after_dollar[..token_len];

            if let Some(skill) = lookup_codex_skill(raw_token, skills_by_name) {
                push_codex_skill_input(skill, &mut seen, &mut skill_inputs);
            }
        }

        search_from = dollar_idx + 1;
    }

    (normalized_text, skill_inputs)
}

pub fn map_prompt_to_codex_inputs(
    submission: &PromptSubmission,
    skills_by_name: &HashMap<String, SlashCommand>,
) -> Vec<Value> {
    let (resolved_text, skill_inputs) =
        extract_codex_skill_inputs(&submission.text, skills_by_name);

    let mut inputs = Vec::new();

    if !resolved_text.is_empty() {
        inputs.push(json!({
            "type": "text",
            "text": resolved_text,
            "text_elements": [],
        }));
    }

    for image in &submission.images {
        if !image.base64_data.is_empty() {
            let data_url = format!("data:{};base64,{}", image.media_type, image.base64_data);

            inputs.push(json!({
                "type": "image",
                "url": data_url,
            }));
        }
    }

    for reference in &submission.references {
        let path = if reference.absolute_path.is_empty() {
            &reference.relative_path
        } else {
            &reference.absolute_path
        };

        inputs.push(json!({
            "type": "mention",
            "name": reference.relative_path,
            "path": path,
        }));
    }

    inputs.extend(skill_inputs);

    inputs
}

pub fn map_mcp_servers_to_codex_config(servers: &[McpServerConfig]) -> Option<Value> {
    let mut map = Map::new();

    for server in servers {
        if !server.enabled {
            continue;
        }

        let name = server.name.trim();

        if name.is_empty() {
            continue;
        }

        let entry = match &server.transport {
            McpTransportConfig::Http { url, headers, .. } => {
                let mut obj = Map::new();

                obj.insert("url".to_string(), Value::String(url.clone()));

                if !headers.is_empty() {
                    let mut hdrs = Map::new();

                    for item in headers {
                        hdrs.insert(item.name.clone(), Value::String(item.value.clone()));
                    }

                    obj.insert("http_headers".to_string(), Value::Object(hdrs));
                }

                Value::Object(obj)
            }
            McpTransportConfig::Stdio {
                command, args, env, ..
            } => {
                let mut obj = Map::new();

                obj.insert("command".to_string(), Value::String(command.clone()));

                if !args.is_empty() {
                    obj.insert(
                        "args".to_string(),
                        Value::Array(args.iter().cloned().map(Value::String).collect()),
                    );
                }

                if !env.is_empty() {
                    let mut env_obj = Map::new();

                    for item in env {
                        env_obj.insert(item.name.clone(), Value::String(item.value.clone()));
                    }

                    obj.insert("env".to_string(), Value::Object(env_obj));
                }

                Value::Object(obj)
            }
            McpTransportConfig::Sse { .. } => continue,
        };

        map.insert(name.to_string(), entry);
    }

    if map.is_empty() {
        None
    } else {
        Some(Value::Object(map))
    }
}
