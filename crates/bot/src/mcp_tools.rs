//! Built-in MCP tool provider exposing Bot tools (`bot_memory_forget` and `bot_item_*`, plus
//! upcoming automation tools) exclusively to grants with a `BotMcpContext`.

use std::sync::Arc;

use nmd_base::FieldPatch;
use nmd_base::id::{BotAutomationId, ChatId};
use nmd_chat::agent_client::BoxFuture;
use nmd_chat::mcp::{BuiltinMcpGrant, BuiltinToolProvider};
use nmd_protocol::bot::{
    BotActorType, BotAutomationPrecheck, BotAutomationSchedule, BotAutomationTargetMode,
    BotItemLink, BotItemLinkType, BotItemQuestion, BotItemStatus,
    DEFAULT_BOT_PRECHECK_TIMEOUT_SECS,
};
use rmcp::model::{CallToolResult, ContentBlock, JsonObject, Tool, ToolAnnotations};
use serde_json::{Map, Value, json};

use crate::items::{BotItemRef, CreateBotItemRequest, UpdateBotItemRequest};
use crate::schedule::describe_schedule;
use crate::service::{BotRuntimeService, CreateBotAutomationRequest, UpdateBotAutomationRequest};

pub const BOT_MEMORY_FORGET_TOOL_NAME: &str = "bot_memory_forget";
pub const BOT_ITEM_ADD_TOOL_NAME: &str = "bot_item_add";
pub const BOT_ITEM_UPDATE_TOOL_NAME: &str = "bot_item_update";
pub const BOT_ITEM_LIST_TOOL_NAME: &str = "bot_item_list";
pub const BOT_ITEM_SHOW_TOOL_NAME: &str = "bot_item_show";
pub const BOT_AUTOMATION_CREATE_TOOL_NAME: &str = "bot_automation_create";
pub const BOT_AUTOMATION_LIST_TOOL_NAME: &str = "bot_automation_list";
pub const BOT_AUTOMATION_UPDATE_TOOL_NAME: &str = "bot_automation_update";

const DEFAULT_ITEM_LIST_LIMIT: usize = 50;
const MAX_ITEM_LIST_LIMIT: usize = 200;

/// Registers Bot-scoped MCP tools on `ChatRuntime`'s loopback `BuiltinMcpServer`.
pub struct BotMcpToolProvider {
    service: BotRuntimeService,
}

impl BotMcpToolProvider {
    pub fn new(service: BotRuntimeService) -> Self {
        Self { service }
    }
}

fn schema_from_value(value: Value) -> Arc<JsonObject> {
    let map = match value {
        Value::Object(map) => map,
        _ => JsonObject::new(),
    };

    Arc::new(map)
}

fn links_schema() -> Value {
    json!({
        "type": "array",
        "description": "Optional related links (chats, PRs, URLs, files, worktrees, automations).",
        "items": {
            "type": "object",
            "properties": {
                "link_type": {
                    "type": "string",
                    "enum": ["chat", "worktree", "pr", "url", "file", "automation"]
                },
                "target": {
                    "type": "string",
                    "minLength": 1
                },
                "label": {
                    "type": "string"
                }
            },
            "required": ["link_type", "target"],
            "additionalProperties": false
        }
    })
}

fn bot_memory_forget_tool_definition() -> Tool {
    let mut tool = Tool::new(
        BOT_MEMORY_FORGET_TOOL_NAME,
        "Remove or retire a matching entry from this Bot's MEMORY.md and record an undoable history entry. Use this instead of deleting lines directly from MEMORY.md.",
        schema_from_value(json!({
            "type": "object",
            "properties": {
                "entry": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Exact entry or distinguishing substring to remove from MEMORY.md."
                }
            },
            "required": ["entry"],
            "additionalProperties": false
        })),
    );

    tool.title = Some("Forget Bot Memory Entry".to_string());

    tool.annotations = Some(
        ToolAnnotations::with_title("Forget Bot Memory Entry")
            .read_only(false)
            .destructive(false)
            .idempotent(true)
            .open_world(false),
    );

    tool
}

fn bot_item_add_tool_definition() -> Tool {
    let mut tool = Tool::new(
        BOT_ITEM_ADD_TOOL_NAME,
        "Create a tracked work item on this Bot's board. Returns its sequential `#number` and optimistic-lock `version`.",
        schema_from_value(json!({
            "type": "object",
            "properties": {
                "title": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Short task summary."
                },
                "description": {
                    "type": "string",
                    "description": "Detailed context or background."
                },
                "done_means": {
                    "type": "string",
                    "description": "Concrete completion criteria."
                },
                "status": {
                    "type": "string",
                    "enum": ["planned", "working", "waiting", "needs_you"],
                    "default": "planned"
                },
                "wait_note": {
                    "type": "string",
                    "description": "Short note describing what this item is waiting on."
                },
                "ask": {
                    "type": "string",
                    "description": "Question for the owner (required when status is `needs_you`)."
                },
                "options": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional quick-reply options for a `needs_you` question."
                },
                "links": links_schema()
            },
            "required": ["title"],
            "additionalProperties": false
        })),
    );

    tool.title = Some("Create Bot Work Item".to_string());

    tool.annotations = Some(
        ToolAnnotations::with_title("Create Bot Work Item")
            .read_only(false)
            .destructive(false)
            .idempotent(false)
            .open_world(false),
    );

    tool
}

fn bot_item_update_tool_definition() -> Tool {
    let mut tool = Tool::new(
        BOT_ITEM_UPDATE_TOOL_NAME,
        "Update an existing Bot work item by `#number`. Pass `status: \"needs_you\"` with `ask` (and optional `options`) to notify the owner for a decision.",
        schema_from_value(json!({
            "type": "object",
            "properties": {
                "number": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Bot-scoped sequential item number."
                },
                "expected_version": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Optional optimistic-lock version check."
                },
                "title": { "type": "string" },
                "description": { "type": "string" },
                "done_means": { "type": "string" },
                "status": {
                    "type": "string",
                    "enum": ["planned", "working", "waiting", "needs_you", "done", "canceled"]
                },
                "wait_note": {
                    "type": ["string", "null"],
                    "description": "Set a wait note, or pass null to clear it."
                },
                "comment": {
                    "type": "string",
                    "description": "Append a progress comment to the item timeline."
                },
                "ask": {
                    "type": "string",
                    "description": "Question prompt for the owner when moving to `needs_you`."
                },
                "options": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Quick-reply choices accompanying `ask`."
                },
                "clear_question": {
                    "type": "boolean",
                    "description": "Set true to clear an attached question."
                },
                "links": links_schema()
            },
            "required": ["number"],
            "additionalProperties": false
        })),
    );

    tool.title = Some("Update Bot Work Item".to_string());

    tool.annotations = Some(
        ToolAnnotations::with_title("Update Bot Work Item")
            .read_only(false)
            .destructive(false)
            .idempotent(false)
            .open_world(false),
    );

    tool
}

fn bot_item_list_tool_definition() -> Tool {
    let mut tool = Tool::new(
        BOT_ITEM_LIST_TOOL_NAME,
        "List work items on this Bot's board, optionally filtered by status.",
        schema_from_value(json!({
            "type": "object",
            "properties": {
                "status": {
                    "type": "string",
                    "enum": ["planned", "working", "waiting", "needs_you", "done", "canceled"]
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_ITEM_LIST_LIMIT,
                    "default": DEFAULT_ITEM_LIST_LIMIT
                }
            },
            "additionalProperties": false
        })),
    );

    tool.title = Some("List Bot Work Items".to_string());

    tool.annotations = Some(
        ToolAnnotations::with_title("List Bot Work Items")
            .read_only(true)
            .destructive(false)
            .idempotent(true)
            .open_world(false),
    );

    tool
}

fn bot_item_show_tool_definition() -> Tool {
    let mut tool = Tool::new(
        BOT_ITEM_SHOW_TOOL_NAME,
        "Inspect one Bot work item by `#number` together with its full timeline events.",
        schema_from_value(json!({
            "type": "object",
            "properties": {
                "number": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Bot-scoped sequential item number."
                }
            },
            "required": ["number"],
            "additionalProperties": false
        })),
    );

    tool.title = Some("Show Bot Work Item".to_string());

    tool.annotations = Some(
        ToolAnnotations::with_title("Show Bot Work Item")
            .read_only(true)
            .destructive(false)
            .idempotent(true)
            .open_world(false),
    );

    tool
}

fn schedule_schema() -> Value {
    json!({
        "type": "object",
        "description": "Schedule object tagged by `type`: `hourly` ({minute}), `daily` ({hour, minute}), `weekdays` ({hour, minute}), `weekly` ({day_of_week, hour, minute}), `cron` ({expression}), or `once` ({runAtMs})."
    })
}

fn precheck_schema() -> Value {
    json!({
        "type": ["object", "null"],
        "description": "Optional shell command checked before scheduled runs ({ command, timeout_secs? }). Exit 0 runs the prompt; non-zero skips."
    })
}

fn bot_automation_create_tool_definition() -> Tool {
    let mut tool = Tool::new(
        BOT_AUTOMATION_CREATE_TOOL_NAME,
        "Create a recurring scheduled automation or one-shot reminder owned by this Bot.",
        schema_from_value(json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Short automation label."
                },
                "prompt": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Instructions executed when the schedule triggers."
                },
                "schedule": schedule_schema(),
                "timezone": {
                    "type": "string",
                    "description": "Optional timezone (`local`, `UTC`, or `±HH:MM`). Defaults to host local timezone."
                },
                "target_mode": {
                    "description": "Where runs execute: `new_chat`, `home_chat`, or `{ type: \"specificChat\", chatId: \"...\" }`."
                },
                "precheck": precheck_schema(),
                "enabled": {
                    "type": "boolean",
                    "default": true
                },
                "missed_run_grace_ms": {
                    "type": "integer",
                    "minimum": 0
                }
            },
            "required": ["name", "prompt", "schedule"],
            "additionalProperties": false
        })),
    );

    tool.title = Some("Create Bot Automation".to_string());

    tool.annotations = Some(
        ToolAnnotations::with_title("Create Bot Automation")
            .read_only(false)
            .destructive(false)
            .idempotent(false)
            .open_world(false),
    );

    tool
}

fn bot_automation_list_tool_definition() -> Tool {
    let mut tool = Tool::new(
        BOT_AUTOMATION_LIST_TOOL_NAME,
        "List scheduled automations and one-shot reminders configured for this Bot.",
        schema_from_value(json!({
            "type": "object",
            "properties": {
                "include_disabled": {
                    "type": "boolean",
                    "default": true
                }
            },
            "additionalProperties": false
        })),
    );

    tool.title = Some("List Bot Automations".to_string());

    tool.annotations = Some(
        ToolAnnotations::with_title("List Bot Automations")
            .read_only(true)
            .destructive(false)
            .idempotent(true)
            .open_world(false),
    );

    tool
}

fn bot_automation_update_tool_definition() -> Tool {
    let mut tool = Tool::new(
        BOT_AUTOMATION_UPDATE_TOOL_NAME,
        "Pause, resume, edit, or delete an existing Bot automation by `automation_id`.",
        schema_from_value(json!({
            "type": "object",
            "properties": {
                "automation_id": {
                    "type": "string",
                    "minLength": 1
                },
                "name": { "type": "string" },
                "prompt": { "type": "string" },
                "schedule": schedule_schema(),
                "timezone": { "type": ["string", "null"] },
                "target_mode": {},
                "precheck": precheck_schema(),
                "enabled": { "type": "boolean" },
                "missed_run_grace_ms": {
                    "type": "integer",
                    "minimum": 0
                },
                "delete": {
                    "type": "boolean",
                    "default": false
                }
            },
            "required": ["automation_id"],
            "additionalProperties": false
        })),
    );

    tool.title = Some("Update Bot Automation".to_string());

    tool.annotations = Some(
        ToolAnnotations::with_title("Update Bot Automation")
            .read_only(false)
            .destructive(false)
            .idempotent(false)
            .open_world(false),
    );

    tool
}

fn parse_target_mode_arg(raw: &Value) -> Result<BotAutomationTargetMode, String> {
    if let Some(shorthand) = raw.as_str() {
        return match shorthand.trim() {
            "new_chat" | "newChat" => Ok(BotAutomationTargetMode::NewChat),
            "home_chat" | "homeChat" => Ok(BotAutomationTargetMode::HomeChat),
            other => Err(format!(
                "Invalid target_mode `{other}`; expected `new_chat`, `home_chat`, or object."
            )),
        };
    }

    if let Some(obj) = raw.as_object()
        && obj.get("type").and_then(Value::as_str) == Some("specific_chat")
        && let Some(chat_id) = obj
            .get("chat_id")
            .or_else(|| obj.get("chatId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
    {
        return Ok(BotAutomationTargetMode::SpecificChat {
            chat_id: ChatId::from(chat_id.to_string()),
        });
    }

    serde_json::from_value::<BotAutomationTargetMode>(raw.clone())
        .map_err(|err| format!("Invalid `target_mode`: {err}"))
}

fn parse_precheck_value(raw: &Value) -> Result<Option<BotAutomationPrecheck>, String> {
    if raw.is_null() {
        return Ok(None);
    }

    let Some(obj) = raw.as_object() else {
        return Err("`precheck` must be an object or null.".to_string());
    };

    let Some(command) = obj
        .get("command")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
    else {
        return Err("`precheck.command` must be a non-empty string.".to_string());
    };

    let timeout_secs = obj
        .get("timeout_secs")
        .or_else(|| obj.get("timeoutSecs"))
        .and_then(Value::as_u64)
        .map(|secs| secs.min(u64::from(u32::MAX)) as u32)
        .unwrap_or(DEFAULT_BOT_PRECHECK_TIMEOUT_SECS);

    Ok(Some(BotAutomationPrecheck {
        command: command.to_string(),
        timeout_secs,
    }))
}

fn parse_status_arg(args: &Map<String, Value>, key: &str) -> Result<Option<BotItemStatus>, String> {
    let Some(raw) = args.get(key) else {
        return Ok(None);
    };

    let Some(text) = raw.as_str() else {
        return Err(format!("`{key}` must be a string."));
    };

    BotItemStatus::parse(text.trim())
        .map(Some)
        .ok_or_else(|| format!("Invalid item status `{text}`."))
}

fn parse_links_arg(args: &Map<String, Value>) -> Result<Vec<BotItemLink>, String> {
    let Some(raw) = args.get("links") else {
        return Ok(Vec::new());
    };

    let Some(array) = raw.as_array() else {
        return Err("`links` must be an array.".to_string());
    };

    let mut links = Vec::with_capacity(array.len());

    for entry in array {
        let Some(obj) = entry.as_object() else {
            return Err("Each link entry must be an object.".to_string());
        };

        let link_type_raw = obj
            .get("link_type")
            .or_else(|| obj.get("linkType"))
            .and_then(Value::as_str)
            .ok_or_else(|| "Each link requires `link_type`.".to_string())?;

        let link_type = BotItemLinkType::parse(link_type_raw.trim())
            .ok_or_else(|| format!("Invalid link_type `{link_type_raw}`."))?;

        let target = obj
            .get("target")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .ok_or_else(|| "Each link requires a non-empty `target`.".to_string())?
            .to_string();

        let label = obj
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .map(str::to_string);

        links.push(BotItemLink {
            link_type,
            target,
            label,
        });
    }

    Ok(links)
}

fn parse_options_arg(args: &Map<String, Value>) -> Result<Vec<String>, String> {
    let Some(raw) = args.get("options") else {
        return Ok(Vec::new());
    };

    let Some(array) = raw.as_array() else {
        return Err("`options` must be an array of strings.".to_string());
    };

    let mut out = Vec::with_capacity(array.len());

    for value in array {
        let Some(text) = value.as_str() else {
            return Err("Every option in `options` must be a string.".to_string());
        };

        out.push(text.to_string());
    }

    Ok(out)
}

fn parse_positive_u64(args: &Map<String, Value>, key: &str) -> Result<Option<u64>, String> {
    let Some(raw) = args.get(key) else {
        return Ok(None);
    };

    let Some(num) = raw.as_u64().filter(|value| *value > 0) else {
        return Err(format!("`{key}` must be a positive integer."));
    };

    Ok(Some(num))
}

fn tool_err(message: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(message.into())])
}

impl BuiltinToolProvider for BotMcpToolProvider {
    fn list_tools(&self, grant: &BuiltinMcpGrant) -> Vec<Tool> {
        let Some(ctx) = grant.bot_context.as_ref() else {
            return Vec::new();
        };

        if !ctx.mode.allows_any_tools() {
            return Vec::new();
        }

        let mut tools = vec![
            bot_item_list_tool_definition(),
            bot_item_show_tool_definition(),
            bot_automation_list_tool_definition(),
        ];

        if ctx.mode.allows_writes() {
            tools.push(bot_memory_forget_tool_definition());
            tools.push(bot_item_add_tool_definition());
            tools.push(bot_item_update_tool_definition());
            tools.push(bot_automation_create_tool_definition());
            tools.push(bot_automation_update_tool_definition());
        }

        tools
    }

    fn call_tool<'a>(
        &'a self,
        name: &'a str,
        args: Map<String, Value>,
        grant: &'a BuiltinMcpGrant,
    ) -> BoxFuture<'a, Option<CallToolResult>> {
        Box::pin(async move {
            let ctx = grant.bot_context.as_ref()?;

            if !ctx.mode.allows_any_tools() {
                return None;
            }

            match name {
                BOT_MEMORY_FORGET_TOOL_NAME => {
                    if !ctx.mode.allows_writes() {
                        return Some(tool_err(
                            "bot_memory_forget is not allowed in read-only or reply-only mode.",
                        ));
                    }

                    let Some(entry) = args
                        .get("entry")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                    else {
                        return Some(tool_err("`entry` must be a non-empty string."));
                    };

                    match self
                        .service
                        .forget_memory(
                            ctx.bot_id.clone(),
                            entry.to_string(),
                            Some(grant.chat_id.clone()),
                        )
                        .await
                    {
                        Ok(result) => {
                            let message = if result.removed_lines.is_empty() {
                                "No matching entry found in MEMORY.md.".to_string()
                            } else {
                                format!(
                                    "Removed {} matching entry(s) from MEMORY.md.",
                                    result.removed_lines.len()
                                )
                            };

                            Some(CallToolResult::structured(json!({
                                "removed": !result.removed_lines.is_empty(),
                                "removedCount": result.removed_lines.len(),
                                "removedLines": result.removed_lines,
                                "historyEntryId": result.history_entry.as_ref().map(|entry| entry.id),
                                "message": message,
                            })))
                        }
                        Err(error) => Some(tool_err(error.to_string())),
                    }
                }
                BOT_ITEM_ADD_TOOL_NAME => {
                    if !ctx.mode.allows_writes() {
                        return Some(tool_err(
                            "bot_item_add is not allowed in read-only or reply-only mode.",
                        ));
                    }

                    let Some(title) = args
                        .get("title")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                    else {
                        return Some(tool_err("`title` must be a non-empty string."));
                    };

                    let status = match parse_status_arg(&args, "status") {
                        Ok(Some(BotItemStatus::Done | BotItemStatus::Canceled)) => {
                            return Some(tool_err(
                                "New items must start in planned, working, waiting, or needs_you.",
                            ));
                        }
                        Ok(Some(status)) => status,
                        Ok(None) => BotItemStatus::Planned,
                        Err(msg) => return Some(tool_err(msg)),
                    };

                    let links = match parse_links_arg(&args) {
                        Ok(links) => links,
                        Err(msg) => return Some(tool_err(msg)),
                    };

                    let options = match parse_options_arg(&args) {
                        Ok(options) => options,
                        Err(msg) => return Some(tool_err(msg)),
                    };

                    let question = args
                        .get("ask")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(|ask| BotItemQuestion {
                            ask: ask.to_string(),
                            options,
                            answered_text: None,
                            answered_at_ms: None,
                        });

                    let request = CreateBotItemRequest {
                        bot_id: ctx.bot_id.clone(),
                        origin_chat_id: Some(grant.chat_id.clone()),
                        title: title.to_string(),
                        description: args
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        done_means: args
                            .get("done_means")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        status,
                        wait_note: args
                            .get("wait_note")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|val| !val.is_empty())
                            .map(str::to_string),
                        question,
                        links,
                        actor_type: BotActorType::Bot,
                    };

                    match self.service.create_item(request).await {
                        Ok(item) => Some(CallToolResult::structured(json!({
                            "number": item.number,
                            "version": item.version,
                            "item": item,
                            "message": format!("Created Bot item #{} ({}).", item.number, item.status.as_str()),
                        }))),
                        Err(error) => Some(tool_err(error.to_string())),
                    }
                }
                BOT_ITEM_UPDATE_TOOL_NAME => {
                    if !ctx.mode.allows_writes() {
                        return Some(tool_err(
                            "bot_item_update is not allowed in read-only or reply-only mode.",
                        ));
                    }

                    let number = match parse_positive_u64(&args, "number") {
                        Ok(Some(num)) => num,
                        Ok(None) => return Some(tool_err("`number` is required.")),
                        Err(msg) => return Some(tool_err(msg)),
                    };

                    let expected_version = match parse_positive_u64(&args, "expected_version") {
                        Ok(val) => val,
                        Err(msg) => return Some(tool_err(msg)),
                    };

                    let status = match parse_status_arg(&args, "status") {
                        Ok(val) => val,
                        Err(msg) => return Some(tool_err(msg)),
                    };

                    let append_links = match parse_links_arg(&args) {
                        Ok(links) => links,
                        Err(msg) => return Some(tool_err(msg)),
                    };

                    let options = match parse_options_arg(&args) {
                        Ok(options) => options,
                        Err(msg) => return Some(tool_err(msg)),
                    };

                    let wait_note = match args.get("wait_note") {
                        None => FieldPatch::Unchanged,
                        Some(Value::Null) => FieldPatch::Clear,
                        Some(Value::String(text)) => {
                            let trimmed = text.trim();

                            if trimmed.is_empty() {
                                FieldPatch::Clear
                            } else {
                                FieldPatch::Set(trimmed.to_string())
                            }
                        }
                        Some(_) => {
                            return Some(tool_err("`wait_note` must be a string or null."));
                        }
                    };

                    let clear_question = args
                        .get("clear_question")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);

                    let question = if clear_question {
                        FieldPatch::Clear
                    } else if let Some(ask) = args.get("ask").and_then(Value::as_str) {
                        FieldPatch::Set(BotItemQuestion {
                            ask: ask.to_string(),
                            options,
                            answered_text: None,
                            answered_at_ms: None,
                        })
                    } else {
                        FieldPatch::Unchanged
                    };

                    let request = UpdateBotItemRequest {
                        item_ref: BotItemRef::Number {
                            bot_id: ctx.bot_id.clone(),
                            number,
                        },
                        expected_version,
                        title: args
                            .get("title")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        description: args
                            .get("description")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        done_means: args
                            .get("done_means")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        status,
                        wait_note,
                        question,
                        append_links,
                        comment: args
                            .get("comment")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        actor_type: BotActorType::Bot,
                    };

                    match self.service.update_item(request).await {
                        Ok(item) => Some(CallToolResult::structured(json!({
                            "number": item.number,
                            "version": item.version,
                            "item": item,
                            "message": format!("Updated Bot item #{} (status={}, version={}).", item.number, item.status.as_str(), item.version),
                        }))),
                        Err(error) => Some(tool_err(error.to_string())),
                    }
                }
                BOT_ITEM_LIST_TOOL_NAME => {
                    let status = match parse_status_arg(&args, "status") {
                        Ok(val) => val,
                        Err(msg) => return Some(tool_err(msg)),
                    };

                    let limit = match parse_positive_u64(&args, "limit") {
                        Ok(Some(val)) => (val as usize).min(MAX_ITEM_LIST_LIMIT),
                        Ok(None) => DEFAULT_ITEM_LIST_LIMIT,
                        Err(msg) => return Some(tool_err(msg)),
                    };

                    match self
                        .service
                        .list_items(Some(ctx.bot_id.clone()), status, Some(limit))
                        .await
                    {
                        Ok(items) => Some(CallToolResult::structured(json!({
                            "count": items.len(),
                            "items": items,
                        }))),
                        Err(error) => Some(tool_err(error.to_string())),
                    }
                }
                BOT_ITEM_SHOW_TOOL_NAME => {
                    let number = match parse_positive_u64(&args, "number") {
                        Ok(Some(num)) => num,
                        Ok(None) => return Some(tool_err("`number` is required.")),
                        Err(msg) => return Some(tool_err(msg)),
                    };

                    match self
                        .service
                        .get_item_detail(BotItemRef::Number {
                            bot_id: ctx.bot_id.clone(),
                            number,
                        })
                        .await
                    {
                        Ok(detail) => Some(CallToolResult::structured(json!({
                            "item": detail.item,
                            "events": detail.events,
                        }))),
                        Err(error) => Some(tool_err(error.to_string())),
                    }
                }
                BOT_AUTOMATION_CREATE_TOOL_NAME => {
                    if !ctx.mode.allows_writes() {
                        return Some(tool_err(
                            "bot_automation_create is not allowed in read-only or reply-only mode.",
                        ));
                    }

                    let Some(name) = args
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|val| !val.is_empty())
                    else {
                        return Some(tool_err("`name` must be a non-empty string."));
                    };

                    let Some(prompt) = args
                        .get("prompt")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|val| !val.is_empty())
                    else {
                        return Some(tool_err("`prompt` must be a non-empty string."));
                    };

                    let Some(schedule_val) = args.get("schedule") else {
                        return Some(tool_err("`schedule` is required."));
                    };

                    let schedule: BotAutomationSchedule =
                        match serde_json::from_value(schedule_val.clone()) {
                            Ok(sched) => sched,
                            Err(err) => {
                                return Some(tool_err(format!("Invalid `schedule`: {err}")));
                            }
                        };

                    let target_mode = match args.get("target_mode") {
                        Some(raw) => match parse_target_mode_arg(raw) {
                            Ok(mode) => mode,
                            Err(msg) => return Some(tool_err(msg)),
                        },
                        None => BotAutomationTargetMode::NewChat,
                    };

                    let precheck = match args.get("precheck") {
                        Some(raw) => match parse_precheck_value(raw) {
                            Ok(val) => val,
                            Err(msg) => return Some(tool_err(msg)),
                        },
                        None => None,
                    };

                    let enabled = args.get("enabled").and_then(Value::as_bool).unwrap_or(true);

                    let request = CreateBotAutomationRequest {
                        bot_id: ctx.bot_id.clone(),
                        name: name.to_string(),
                        prompt: prompt.to_string(),
                        schedule,
                        timezone: args
                            .get("timezone")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        target_mode,
                        precheck,
                        enabled,
                        missed_run_grace_ms: args
                            .get("missed_run_grace_ms")
                            .and_then(Value::as_u64),
                    };

                    match self.service.create_automation(request).await {
                        Ok(automation) => {
                            let desc = describe_schedule(&automation.schedule);

                            Some(CallToolResult::structured(json!({
                                "id": automation.id.as_str(),
                                "nextRunAtMs": automation.next_run_at_ms,
                                "scheduleDescription": desc,
                                "automation": automation,
                                "message": format!("Created automation `{}` ({desc}).", automation.name),
                            })))
                        }
                        Err(error) => Some(tool_err(error.to_string())),
                    }
                }
                BOT_AUTOMATION_LIST_TOOL_NAME => {
                    let include_disabled = args
                        .get("include_disabled")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);

                    match self
                        .service
                        .list_automations(Some(ctx.bot_id.clone()), include_disabled)
                        .await
                    {
                        Ok(automations) => Some(CallToolResult::structured(json!({
                            "count": automations.len(),
                            "automations": automations,
                        }))),
                        Err(error) => Some(tool_err(error.to_string())),
                    }
                }
                BOT_AUTOMATION_UPDATE_TOOL_NAME => {
                    if !ctx.mode.allows_writes() {
                        return Some(tool_err(
                            "bot_automation_update is not allowed in read-only or reply-only mode.",
                        ));
                    }

                    let Some(auto_id_raw) = args
                        .get("automation_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|val| !val.is_empty())
                    else {
                        return Some(tool_err("`automation_id` must be a non-empty string."));
                    };

                    let automation_id = BotAutomationId::from(auto_id_raw.to_string());

                    // Ensure the target automation belongs to the caller's Bot before mutating.
                    let owned_by_bot = self
                        .service
                        .list_automations(Some(ctx.bot_id.clone()), true)
                        .await
                        .ok()
                        .is_some_and(|list| list.iter().any(|entry| entry.id == automation_id));

                    if !owned_by_bot {
                        return Some(tool_err(format!(
                            "Automation `{auto_id_raw}` not found for this Bot."
                        )));
                    }

                    if args.get("delete").and_then(Value::as_bool).unwrap_or(false) {
                        return match self.service.delete_automation(automation_id).await {
                            Ok(deleted) => Some(CallToolResult::structured(json!({
                                "deleted": deleted,
                                "automationId": auto_id_raw,
                            }))),
                            Err(error) => Some(tool_err(error.to_string())),
                        };
                    }

                    let schedule = match args.get("schedule") {
                        Some(val) => {
                            match serde_json::from_value::<BotAutomationSchedule>(val.clone()) {
                                Ok(sched) => Some(sched),
                                Err(err) => {
                                    return Some(tool_err(format!("Invalid `schedule`: {err}")));
                                }
                            }
                        }
                        None => None,
                    };

                    let timezone = match args.get("timezone") {
                        None => FieldPatch::Unchanged,
                        Some(Value::Null) => FieldPatch::Clear,
                        Some(Value::String(text)) => FieldPatch::Set(text.clone()),
                        Some(_) => {
                            return Some(tool_err("`timezone` must be a string or null."));
                        }
                    };

                    let target_mode = match args.get("target_mode") {
                        Some(raw) => match parse_target_mode_arg(raw) {
                            Ok(mode) => Some(mode),
                            Err(msg) => return Some(tool_err(msg)),
                        },
                        None => None,
                    };

                    let precheck = match args.get("precheck") {
                        None => FieldPatch::Unchanged,
                        Some(raw) => match parse_precheck_value(raw) {
                            Ok(Some(val)) => FieldPatch::Set(val),
                            Ok(None) => FieldPatch::Clear,
                            Err(msg) => return Some(tool_err(msg)),
                        },
                    };

                    let request = UpdateBotAutomationRequest {
                        automation_id,
                        name: args.get("name").and_then(Value::as_str).map(str::to_string),
                        prompt: args
                            .get("prompt")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        schedule,
                        timezone,
                        target_mode,
                        precheck,
                        enabled: args.get("enabled").and_then(Value::as_bool),
                        missed_run_grace_ms: args
                            .get("missed_run_grace_ms")
                            .and_then(Value::as_u64),
                    };

                    match self.service.update_automation(request).await {
                        Ok(automation) => Some(CallToolResult::structured(json!({
                            "id": automation.id.as_str(),
                            "nextRunAtMs": automation.next_run_at_ms,
                            "automation": automation,
                            "message": format!("Updated automation `{}`.", automation.name),
                        }))),
                        Err(error) => Some(tool_err(error.to_string())),
                    }
                }
                _ => None,
            }
        })
    }
}
