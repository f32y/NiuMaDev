//! Built-in MCP tool provider exposing Bot tools (`bot_memory_forget`, `bot_item_*`, and
//! `bot_automation_*`) exclusively to grants with a `BotMcpContext`.

use std::sync::Arc;

use nmd_base::FieldPatch;
use nmd_base::id::{BotAutomationId, ChatId};
use nmd_chat::agent_client::BoxFuture;
use nmd_chat::mcp::{BotMcpContext, BuiltinMcpGrant, BuiltinToolProvider};
use nmd_protocol::bot::{
    BotActorType, BotAutomationPrecheck, BotAutomationSchedule, BotAutomationTargetMode,
    BotItemLink, BotItemLinkType, BotItemQuestion, BotItemStatus,
    DEFAULT_BOT_PRECHECK_TIMEOUT_SECS,
};
use rmcp::model::{CallToolResult, ContentBlock, JsonObject, Tool, ToolAnnotations};
use schemars::{JsonSchema, schema_for};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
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

#[derive(Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum ItemStatusArg {
    Planned,
    Working,
    Waiting,
    NeedsYou,
    Done,
    Canceled,
}

impl From<ItemStatusArg> for BotItemStatus {
    fn from(value: ItemStatusArg) -> Self {
        match value {
            ItemStatusArg::Planned => Self::Planned,
            ItemStatusArg::Working => Self::Working,
            ItemStatusArg::Waiting => Self::Waiting,
            ItemStatusArg::NeedsYou => Self::NeedsYou,
            ItemStatusArg::Done => Self::Done,
            ItemStatusArg::Canceled => Self::Canceled,
        }
    }
}

#[derive(Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum ItemLinkTypeArg {
    Chat,
    Worktree,
    Pr,
    Url,
    File,
    Automation,
}

impl From<ItemLinkTypeArg> for BotItemLinkType {
    fn from(value: ItemLinkTypeArg) -> Self {
        match value {
            ItemLinkTypeArg::Chat => Self::Chat,
            ItemLinkTypeArg::Worktree => Self::Worktree,
            ItemLinkTypeArg::Pr => Self::Pr,
            ItemLinkTypeArg::Url => Self::Url,
            ItemLinkTypeArg::File => Self::File,
            ItemLinkTypeArg::Automation => Self::Automation,
        }
    }
}

#[derive(Deserialize, JsonSchema)]
struct ItemLinkArg {
    #[serde(alias = "linkType")]
    link_type: ItemLinkTypeArg,
    #[schemars(length(min = 1))]
    target: String,
    #[serde(default)]
    label: Option<String>,
}

impl ItemLinkArg {
    fn into_link(self) -> Result<BotItemLink, String> {
        let target = require_non_empty(&self.target, "Each link requires a non-empty `target`.")?;
        let label = trim_non_empty(self.label);

        Ok(BotItemLink {
            link_type: self.link_type.into(),
            target,
            label,
        })
    }
}

#[derive(Deserialize, JsonSchema)]
struct ForgetMemoryArgs {
    /// Exact entry or distinguishing substring to remove from MEMORY.md.
    #[schemars(length(min = 1))]
    entry: String,
}

#[derive(Deserialize, JsonSchema)]
struct ItemAddArgs {
    /// Short task summary.
    #[schemars(length(min = 1))]
    title: String,
    /// Detailed context or background.
    #[serde(default)]
    description: Option<String>,
    /// Concrete completion criteria.
    #[serde(default)]
    done_means: Option<String>,
    /// Initial status (`planned`, `working`, `waiting`, or `needs_you`).
    #[serde(default)]
    status: Option<ItemStatusArg>,
    /// Short note describing what this item is waiting on.
    #[serde(default)]
    wait_note: Option<String>,
    /// Question for the owner (required when status is `needs_you`).
    #[serde(default)]
    ask: Option<String>,
    /// Optional quick-reply options for a `needs_you` question.
    #[serde(default)]
    options: Vec<String>,
    /// Optional related links (chats, PRs, URLs, files, worktrees, automations).
    #[serde(default)]
    links: Vec<ItemLinkArg>,
}

#[derive(Deserialize, JsonSchema)]
struct ItemUpdateArgs {
    /// Bot-scoped sequential item number.
    #[schemars(range(min = 1))]
    number: u64,
    /// Optional optimistic-lock version check.
    #[serde(default)]
    #[schemars(range(min = 1))]
    expected_version: Option<u64>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    done_means: Option<String>,
    #[serde(default)]
    status: Option<ItemStatusArg>,
    /// Set a wait note, or pass null to clear it.
    #[serde(default, deserialize_with = "deserialize_present_option")]
    wait_note: Option<Option<String>>,
    /// Append a progress comment to the item timeline.
    #[serde(default)]
    comment: Option<String>,
    /// Question prompt for the owner when moving to `needs_you`.
    #[serde(default)]
    ask: Option<String>,
    /// Quick-reply choices accompanying `ask`.
    #[serde(default)]
    options: Vec<String>,
    /// Set true to clear an attached question.
    #[serde(default)]
    clear_question: bool,
    /// Optional related links (chats, PRs, URLs, files, worktrees, automations).
    #[serde(default)]
    links: Vec<ItemLinkArg>,
}

#[derive(Deserialize, JsonSchema)]
struct ItemListArgs {
    #[serde(default)]
    status: Option<ItemStatusArg>,
    #[serde(default)]
    #[schemars(range(min = 1, max = 200))]
    limit: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
struct ItemShowArgs {
    /// Bot-scoped sequential item number.
    #[schemars(range(min = 1))]
    number: u64,
}

#[derive(Deserialize, JsonSchema)]
struct AutomationCreateArgs {
    /// Short automation label.
    #[schemars(length(min = 1))]
    name: String,
    /// Instructions executed when the schedule triggers.
    #[schemars(length(min = 1))]
    prompt: String,
    /// Schedule object tagged by `type`: `hourly` ({minute}), `daily` ({hour, minute}), `weekdays` ({hour, minute}), `weekly` ({day_of_week, hour, minute}), `cron` ({expression}), or `once` ({runAtMs}).
    schedule: Value,
    /// Optional timezone (`local`, `UTC`, or `±HH:MM`). Defaults to host local timezone.
    #[serde(default)]
    timezone: Option<String>,
    /// Where runs execute: `new_chat`, `home_chat`, or `{ type: "specificChat", chatId: "..." }`.
    #[serde(default)]
    target_mode: Option<Value>,
    /// Optional shell command checked before scheduled runs ({ command, timeout_secs? }). Exit 0 runs the prompt; non-zero skips.
    #[serde(default)]
    precheck: Option<Value>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    missed_run_grace_ms: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
struct AutomationListArgs {
    #[serde(default)]
    include_disabled: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
struct AutomationUpdateArgs {
    #[schemars(length(min = 1))]
    automation_id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    prompt: Option<String>,
    /// Schedule object tagged by `type`: `hourly`, `daily`, `weekdays`, `weekly`, `cron`, or `once`.
    #[serde(default)]
    schedule: Option<Value>,
    #[serde(default, deserialize_with = "deserialize_present_option")]
    timezone: Option<Option<String>>,
    #[serde(default)]
    target_mode: Option<Value>,
    /// Optional shell command checked before scheduled runs ({ command, timeout_secs? }) or null to clear.
    #[serde(default, deserialize_with = "deserialize_present_value")]
    precheck: Option<Value>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    missed_run_grace_ms: Option<u64>,
    #[serde(default)]
    delete: bool,
}

fn deserialize_present_option<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(Some)
}

fn deserialize_present_value<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

fn build_tool<A: JsonSchema>(
    name: &'static str,
    title: &'static str,
    description: &'static str,
    read_only: bool,
    idempotent: bool,
) -> Tool {
    let schema = match serde_json::to_value(schema_for!(A)) {
        Ok(Value::Object(map)) => Arc::new(map),
        _ => Arc::new(JsonObject::new()),
    };

    let mut tool = Tool::new(name, description, schema);
    tool.title = Some(title.to_string());

    tool.annotations = Some(
        ToolAnnotations::with_title(title)
            .read_only(read_only)
            .destructive(false)
            .idempotent(idempotent)
            .open_world(false),
    );

    tool
}

fn tool_err(message: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(message.into())])
}

fn parse_tool_args<A: DeserializeOwned>(args: Map<String, Value>) -> Result<A, String> {
    serde_json::from_value(Value::Object(args)).map_err(|err| format!("Invalid arguments: {err}"))
}

fn require_writes(ctx: &BotMcpContext, tool_name: &str) -> Result<(), String> {
    if ctx.mode.allows_writes() {
        Ok(())
    } else {
        Err(format!(
            "{tool_name} is not allowed in read-only or reply-only mode."
        ))
    }
}

fn require_non_empty(raw: &str, err_msg: &str) -> Result<String, String> {
    let trimmed = raw.trim();

    if trimmed.is_empty() {
        Err(err_msg.to_string())
    } else {
        Ok(trimmed.to_string())
    }
}

fn trim_non_empty(raw: Option<String>) -> Option<String> {
    raw.and_then(|value| {
        let trimmed = value.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    })
}

fn require_positive(value: u64, key: &str) -> Result<u64, String> {
    if value > 0 {
        Ok(value)
    } else {
        Err(format!("`{key}` must be a positive integer."))
    }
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

impl BotMcpToolProvider {
    async fn handle_memory_forget(
        &self,
        args: Map<String, Value>,
        grant: &BuiltinMcpGrant,
        ctx: &BotMcpContext,
    ) -> Result<Value, String> {
        require_writes(ctx, BOT_MEMORY_FORGET_TOOL_NAME)?;
        let parsed: ForgetMemoryArgs = parse_tool_args(args)?;
        let entry = require_non_empty(&parsed.entry, "`entry` must be a non-empty string.")?;

        let result = self
            .service
            .forget_memory(ctx.bot_id.clone(), entry, Some(grant.chat_id.clone()))
            .await
            .map_err(|err| err.to_string())?;

        let message = if result.removed_lines.is_empty() {
            "No matching entry found in MEMORY.md.".to_string()
        } else {
            format!(
                "Removed {} matching entry(s) from MEMORY.md.",
                result.removed_lines.len()
            )
        };

        Ok(json!({
            "removed": !result.removed_lines.is_empty(),
            "removedCount": result.removed_lines.len(),
            "removedLines": result.removed_lines,
            "historyEntryId": result.history_entry.as_ref().map(|entry| entry.id),
            "message": message,
        }))
    }

    async fn handle_item_add(
        &self,
        args: Map<String, Value>,
        grant: &BuiltinMcpGrant,
        ctx: &BotMcpContext,
    ) -> Result<Value, String> {
        require_writes(ctx, BOT_ITEM_ADD_TOOL_NAME)?;
        let parsed: ItemAddArgs = parse_tool_args(args)?;
        let title = require_non_empty(&parsed.title, "`title` must be a non-empty string.")?;

        let status = match parsed.status.map(BotItemStatus::from) {
            Some(BotItemStatus::Done | BotItemStatus::Canceled) => {
                return Err(
                    "New items must start in planned, working, waiting, or needs_you.".to_string(),
                );
            }
            Some(status) => status,
            None => BotItemStatus::Planned,
        };

        let links = parsed
            .links
            .into_iter()
            .map(ItemLinkArg::into_link)
            .collect::<Result<Vec<_>, _>>()?;

        let options = parsed.options;

        let question = trim_non_empty(parsed.ask).map(|ask| BotItemQuestion {
            ask,
            options,
            answered_text: None,
            answered_at_ms: None,
        });

        let item = self
            .service
            .create_item(CreateBotItemRequest {
                bot_id: ctx.bot_id.clone(),
                origin_chat_id: Some(grant.chat_id.clone()),
                title,
                description: parsed.description.unwrap_or_default(),
                done_means: parsed.done_means.unwrap_or_default(),
                status,
                wait_note: trim_non_empty(parsed.wait_note),
                question,
                links,
                actor_type: BotActorType::Bot,
            })
            .await
            .map_err(|err| err.to_string())?;

        Ok(json!({
            "number": item.number,
            "version": item.version,
            "item": item,
            "message": format!("Created Bot item #{} ({}).", item.number, item.status.as_str()),
        }))
    }

    async fn handle_item_update(
        &self,
        args: Map<String, Value>,
        ctx: &BotMcpContext,
    ) -> Result<Value, String> {
        require_writes(ctx, BOT_ITEM_UPDATE_TOOL_NAME)?;
        let parsed: ItemUpdateArgs = parse_tool_args(args)?;
        let number = require_positive(parsed.number, "number")?;

        let expected_version = parsed
            .expected_version
            .map(|val| require_positive(val, "expected_version"))
            .transpose()?;

        let append_links = parsed
            .links
            .into_iter()
            .map(ItemLinkArg::into_link)
            .collect::<Result<Vec<_>, _>>()?;

        let wait_note = match parsed.wait_note {
            None => FieldPatch::Unchanged,
            Some(None) => FieldPatch::Clear,
            Some(Some(text)) => match trim_non_empty(Some(text)) {
                Some(clean) => FieldPatch::Set(clean),
                None => FieldPatch::Clear,
            },
        };

        let question = if parsed.clear_question {
            FieldPatch::Clear
        } else if let Some(ask) = parsed.ask {
            FieldPatch::Set(BotItemQuestion {
                ask,
                options: parsed.options,
                answered_text: None,
                answered_at_ms: None,
            })
        } else {
            FieldPatch::Unchanged
        };

        let item = self
            .service
            .update_item(UpdateBotItemRequest {
                item_ref: BotItemRef::Number {
                    bot_id: ctx.bot_id.clone(),
                    number,
                },
                expected_version,
                title: parsed.title,
                description: parsed.description,
                done_means: parsed.done_means,
                status: parsed.status.map(BotItemStatus::from),
                wait_note,
                question,
                append_links,
                comment: parsed.comment,
                actor_type: BotActorType::Bot,
            })
            .await
            .map_err(|err| err.to_string())?;

        Ok(json!({
            "number": item.number,
            "version": item.version,
            "item": item,
            "message": format!("Updated Bot item #{} (status={}, version={}).", item.number, item.status.as_str(), item.version),
        }))
    }

    async fn handle_item_list(
        &self,
        args: Map<String, Value>,
        ctx: &BotMcpContext,
    ) -> Result<Value, String> {
        let parsed: ItemListArgs = parse_tool_args(args)?;

        let limit = match parsed.limit {
            Some(val) => (require_positive(val, "limit")? as usize).min(MAX_ITEM_LIST_LIMIT),
            None => DEFAULT_ITEM_LIST_LIMIT,
        };

        let items = self
            .service
            .list_items(
                Some(ctx.bot_id.clone()),
                parsed.status.map(BotItemStatus::from),
                Some(limit),
            )
            .await
            .map_err(|err| err.to_string())?;

        Ok(json!({
            "count": items.len(),
            "items": items,
        }))
    }

    async fn handle_item_show(
        &self,
        args: Map<String, Value>,
        ctx: &BotMcpContext,
    ) -> Result<Value, String> {
        let parsed: ItemShowArgs = parse_tool_args(args)?;
        let number = require_positive(parsed.number, "number")?;

        let detail = self
            .service
            .get_item_detail(BotItemRef::Number {
                bot_id: ctx.bot_id.clone(),
                number,
            })
            .await
            .map_err(|err| err.to_string())?;

        Ok(json!({
            "item": detail.item,
            "events": detail.events,
        }))
    }

    async fn handle_automation_create(
        &self,
        args: Map<String, Value>,
        ctx: &BotMcpContext,
    ) -> Result<Value, String> {
        require_writes(ctx, BOT_AUTOMATION_CREATE_TOOL_NAME)?;
        let parsed: AutomationCreateArgs = parse_tool_args(args)?;
        let name = require_non_empty(&parsed.name, "`name` must be a non-empty string.")?;
        let prompt = require_non_empty(&parsed.prompt, "`prompt` must be a non-empty string.")?;

        let schedule: BotAutomationSchedule = serde_json::from_value(parsed.schedule)
            .map_err(|err| format!("Invalid `schedule`: {err}"))?;

        let target_mode = match parsed.target_mode {
            Some(raw) => parse_target_mode_arg(&raw)?,
            None => BotAutomationTargetMode::NewChat,
        };

        let precheck = match parsed.precheck {
            Some(raw) => parse_precheck_value(&raw)?,
            None => None,
        };

        let automation = self
            .service
            .create_automation(CreateBotAutomationRequest {
                bot_id: ctx.bot_id.clone(),
                name,
                prompt,
                schedule,
                timezone: parsed.timezone,
                target_mode,
                precheck,
                enabled: parsed.enabled.unwrap_or(true),
                missed_run_grace_ms: parsed.missed_run_grace_ms,
            })
            .await
            .map_err(|err| err.to_string())?;

        let desc = describe_schedule(&automation.schedule);

        Ok(json!({
            "id": automation.id.as_str(),
            "nextRunAtMs": automation.next_run_at_ms,
            "scheduleDescription": desc,
            "automation": automation,
            "message": format!("Created automation `{}` ({desc}).", automation.name),
        }))
    }

    async fn handle_automation_list(
        &self,
        args: Map<String, Value>,
        ctx: &BotMcpContext,
    ) -> Result<Value, String> {
        let parsed: AutomationListArgs = parse_tool_args(args)?;
        let include_disabled = parsed.include_disabled.unwrap_or(true);

        let automations = self
            .service
            .list_automations(Some(ctx.bot_id.clone()), include_disabled)
            .await
            .map_err(|err| err.to_string())?;

        Ok(json!({
            "count": automations.len(),
            "automations": automations,
        }))
    }

    async fn handle_automation_update(
        &self,
        args: Map<String, Value>,
        ctx: &BotMcpContext,
    ) -> Result<Value, String> {
        require_writes(ctx, BOT_AUTOMATION_UPDATE_TOOL_NAME)?;
        let parsed: AutomationUpdateArgs = parse_tool_args(args)?;
        let auto_id_raw = require_non_empty(
            &parsed.automation_id,
            "`automation_id` must be a non-empty string.",
        )?;
        let automation_id = BotAutomationId::from(auto_id_raw.clone());

        // Ensure the target automation belongs to the caller's Bot before mutating.
        let owned_by_bot = self
            .service
            .list_automations(Some(ctx.bot_id.clone()), true)
            .await
            .ok()
            .is_some_and(|list| list.iter().any(|entry| entry.id == automation_id));

        if !owned_by_bot {
            return Err(format!(
                "Automation `{auto_id_raw}` not found for this Bot."
            ));
        }
        if parsed.delete {
            let deleted = self
                .service
                .delete_automation(automation_id)
                .await
                .map_err(|err| err.to_string())?;

            return Ok(json!({
                "deleted": deleted,
                "automationId": auto_id_raw,
            }));
        }

        let schedule = parsed
            .schedule
            .map(|val| {
                serde_json::from_value::<BotAutomationSchedule>(val)
                    .map_err(|err| format!("Invalid `schedule`: {err}"))
            })
            .transpose()?;

        let timezone = match parsed.timezone {
            None => FieldPatch::Unchanged,
            Some(None) => FieldPatch::Clear,
            Some(Some(text)) => FieldPatch::Set(text),
        };

        let target_mode = parsed
            .target_mode
            .as_ref()
            .map(parse_target_mode_arg)
            .transpose()?;

        let precheck = match parsed.precheck {
            None => FieldPatch::Unchanged,
            Some(raw) => match parse_precheck_value(&raw)? {
                Some(val) => FieldPatch::Set(val),
                None => FieldPatch::Clear,
            },
        };

        let automation = self
            .service
            .update_automation(UpdateBotAutomationRequest {
                automation_id,
                name: parsed.name,
                prompt: parsed.prompt,
                schedule,
                timezone,
                target_mode,
                precheck,
                enabled: parsed.enabled,
                missed_run_grace_ms: parsed.missed_run_grace_ms,
            })
            .await
            .map_err(|err| err.to_string())?;

        Ok(json!({
            "id": automation.id.as_str(),
            "nextRunAtMs": automation.next_run_at_ms,
            "automation": automation,
            "message": format!("Updated automation `{}`.", automation.name),
        }))
    }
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
            build_tool::<ItemListArgs>(
                BOT_ITEM_LIST_TOOL_NAME,
                "List Bot Work Items",
                "List work items on this Bot's board, optionally filtered by status.",
                true,
                true,
            ),
            build_tool::<ItemShowArgs>(
                BOT_ITEM_SHOW_TOOL_NAME,
                "Show Bot Work Item",
                "Inspect one Bot work item by `#number` together with its full timeline events.",
                true,
                true,
            ),
            build_tool::<AutomationListArgs>(
                BOT_AUTOMATION_LIST_TOOL_NAME,
                "List Bot Automations",
                "List scheduled automations and one-shot reminders configured for this Bot.",
                true,
                true,
            ),
        ];

        if ctx.mode.allows_writes() {
            tools.push(build_tool::<ForgetMemoryArgs>(
                BOT_MEMORY_FORGET_TOOL_NAME,
                "Forget Bot Memory Entry",
                "Remove or retire a matching entry from this Bot's MEMORY.md and record an undoable history entry. Use this instead of deleting lines directly from MEMORY.md.",
                false,
                true,
            ));

            tools.push(build_tool::<ItemAddArgs>(
                BOT_ITEM_ADD_TOOL_NAME,
                "Create Bot Work Item",
                "Create a tracked work item on this Bot's board. Returns its sequential `#number` and optimistic-lock `version`.",
                false,
                false,
            ));

            tools.push(build_tool::<ItemUpdateArgs>(
                BOT_ITEM_UPDATE_TOOL_NAME,
                "Update Bot Work Item",
                "Update an existing Bot work item by `#number`. Pass `status: \"needs_you\"` with `ask` (and optional `options`) to notify the owner for a decision.",
                false,
                false,
            ));

            tools.push(build_tool::<AutomationCreateArgs>(
                BOT_AUTOMATION_CREATE_TOOL_NAME,
                "Create Bot Automation",
                "Create a recurring scheduled automation or one-shot reminder owned by this Bot.",
                false,
                false,
            ));

            tools.push(build_tool::<AutomationUpdateArgs>(
                BOT_AUTOMATION_UPDATE_TOOL_NAME,
                "Update Bot Automation",
                "Pause, resume, edit, or delete an existing Bot automation by `automation_id`.",
                false,
                false,
            ));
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

            let outcome = match name {
                BOT_MEMORY_FORGET_TOOL_NAME => self.handle_memory_forget(args, grant, ctx).await,
                BOT_ITEM_ADD_TOOL_NAME => self.handle_item_add(args, grant, ctx).await,
                BOT_ITEM_UPDATE_TOOL_NAME => self.handle_item_update(args, ctx).await,
                BOT_ITEM_LIST_TOOL_NAME => self.handle_item_list(args, ctx).await,
                BOT_ITEM_SHOW_TOOL_NAME => self.handle_item_show(args, ctx).await,
                BOT_AUTOMATION_CREATE_TOOL_NAME => self.handle_automation_create(args, ctx).await,
                BOT_AUTOMATION_LIST_TOOL_NAME => self.handle_automation_list(args, ctx).await,
                BOT_AUTOMATION_UPDATE_TOOL_NAME => self.handle_automation_update(args, ctx).await,
                _ => return None,
            };

            Some(match outcome {
                Ok(payload) => CallToolResult::structured(payload),
                Err(message) => tool_err(message),
            })
        })
    }
}
