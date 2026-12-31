//! Built-in MCP tool provider exposing Bot tools (`bot_memory_forget`, `bot_item_*`, and
//! `bot_automation_*`) exclusively to grants with a `BotMcpContext`.

use std::future::Future;
use std::sync::Arc;

use nmd_base::FieldUpdate;
use nmd_base::id::{BotAutomationId, ChatId};
use nmd_chat::agent_client::BoxFuture;
use nmd_chat::mcp::{BotMcpContext, BuiltinMcpGrant, BuiltinToolProvider};
use nmd_protocol::bot::{
    BotActorType, BotAutomationPipeline, BotAutomationPrecheck, BotAutomationSchedule,
    BotAutomationTargetMode, BotItemLink, BotItemLinkType, BotItemQuestion, BotItemStatus,
    BotScriptMode, DEFAULT_BOT_PRECHECK_TIMEOUT_SECS,
};
use rmcp::model::{CallToolResult, ContentBlock, JsonObject, Tool, ToolAnnotations};
use schemars::{JsonSchema, schema_for};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value, json};

use crate::error::BotError;
use crate::items::{BotItemRef, CreateBotItemRequest, UpdateBotItemRequest};
use crate::schedule::describe_schedule;
use crate::service::{
    BotRuntimeService, CreateBotAutomationRequest, UpdateBotAutomationRequest, trim_non_empty,
};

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

struct ToolError(String);

type ToolResult<T = Value> = Result<T, ToolError>;

impl From<String> for ToolError {
    fn from(message: String) -> Self {
        Self(message)
    }
}

impl From<&str> for ToolError {
    fn from(message: &str) -> Self {
        Self(message.to_string())
    }
}

impl From<BotError> for ToolError {
    fn from(error: BotError) -> Self {
        Self(error.to_string())
    }
}

#[derive(Deserialize, JsonSchema)]
struct ItemLinkArg {
    #[serde(alias = "linkType")]
    link_type: BotItemLinkType,
    #[schemars(length(min = 1))]
    target: String,
    #[serde(default)]
    label: Option<String>,
}

impl ItemLinkArg {
    fn into_link(self) -> ToolResult<BotItemLink> {
        Ok(BotItemLink {
            link_type: self.link_type,
            target: require_non_empty(&self.target, "Each link requires a non-empty `target`.")?,
            label: trim_non_empty(self.label),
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
    status: Option<BotItemStatus>,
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
    status: Option<BotItemStatus>,
    /// Set a wait note, or pass null to clear it.
    #[serde(default, deserialize_with = "deserialize_present")]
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
    status: Option<BotItemStatus>,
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
    /// Instructions executed when the schedule triggers (optional when `pipeline` is configured).
    #[serde(default)]
    prompt: Option<String>,
    /// Schedule object tagged by `type`: `hourly`, `daily`, `weekdays`, `weekly`, `cron`, or `once`.
    schedule: BotAutomationSchedule,
    /// Optional timezone (`local`, `UTC`, or `±HH:MM`). Defaults to host local timezone.
    #[serde(default)]
    timezone: Option<String>,
    /// Where runs execute: `new_chat`, `home_chat`, or `{ type: "specificChat", chatId: "..." }`.
    #[serde(default)]
    target_mode: Option<Value>,
    /// Optional shell command checked before scheduled runs ({ command, timeout_secs?, cwd?, mode? }).
    #[serde(default)]
    precheck: Option<Value>,
    /// Optional declarative Fan-out / Fan-in multi-harness pipeline configuration.
    #[serde(default)]
    pipeline: Option<BotAutomationPipeline>,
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
    schedule: Option<BotAutomationSchedule>,
    #[serde(default, deserialize_with = "deserialize_present")]
    timezone: Option<Option<String>>,
    #[serde(default)]
    target_mode: Option<Value>,
    /// Optional shell command checked before scheduled runs ({ command, timeout_secs?, cwd?, mode? }) or null to clear.
    #[serde(default, deserialize_with = "deserialize_present")]
    precheck: Option<Value>,
    /// Optional Fan-out / Fan-in pipeline configuration or null to clear.
    #[serde(default, deserialize_with = "deserialize_present")]
    pipeline: Option<Option<BotAutomationPipeline>>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    missed_run_grace_ms: Option<u64>,
    #[serde(default)]
    delete: bool,
}

fn deserialize_present<'de, T, D>(deserializer: D) -> Result<Option<T>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    T::deserialize(deserializer).map(Some)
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

async fn dispatch_tool<A, F, Fut>(
    args: Map<String, Value>,
    ctx: &BotMcpContext,
    name: &str,
    writes: bool,
    handler: F,
) -> ToolResult
where
    A: DeserializeOwned,
    F: FnOnce(A) -> Fut,
    Fut: Future<Output = ToolResult>,
{
    if writes && !ctx.mode.allows_writes() {
        return Err(format!("{name} is not allowed in read-only or reply-only mode.").into());
    }

    let parsed: A = serde_json::from_value(Value::Object(args))
        .map_err(|err| format!("Invalid arguments: {err}"))?;

    handler(parsed).await
}

fn require_non_empty(raw: &str, err_msg: &str) -> ToolResult<String> {
    let trimmed = raw.trim();

    if trimmed.is_empty() {
        Err(err_msg.into())
    } else {
        Ok(trimmed.to_string())
    }
}

fn require_positive(value: u64, key: &str) -> ToolResult<u64> {
    if value > 0 {
        Ok(value)
    } else {
        Err(format!("`{key}` must be a positive integer.").into())
    }
}

fn parse_links(raw: Vec<ItemLinkArg>) -> ToolResult<Vec<BotItemLink>> {
    raw.into_iter().map(ItemLinkArg::into_link).collect()
}

fn parse_target_mode_arg(raw: &Value) -> ToolResult<BotAutomationTargetMode> {
    if let Some(shorthand) = raw.as_str() {
        return match shorthand.trim() {
            "new_chat" | "newChat" => Ok(BotAutomationTargetMode::NewChat),
            "home_chat" | "homeChat" => Ok(BotAutomationTargetMode::HomeChat),
            other => Err(format!(
                "Invalid target_mode `{other}`; expected `new_chat`, `home_chat`, or object."
            )
            .into()),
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
        .map_err(|err| format!("Invalid `target_mode`: {err}").into())
}

fn parse_precheck_value(raw: &Value) -> ToolResult<Option<BotAutomationPrecheck>> {
    if raw.is_null() {
        return Ok(None);
    }

    let Some(obj) = raw.as_object() else {
        return Err("`precheck` must be an object or null.".into());
    };

    let Some(command) = obj
        .get("command")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
    else {
        return Err("`precheck.command` must be a non-empty string.".into());
    };

    let timeout_secs = obj
        .get("timeout_secs")
        .or_else(|| obj.get("timeoutSecs"))
        .and_then(Value::as_u64)
        .map(|secs| secs.min(u64::from(u32::MAX)) as u32)
        .unwrap_or(DEFAULT_BOT_PRECHECK_TIMEOUT_SECS);

    let cwd = obj
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string);

    let mode = match obj.get("mode") {
        None | Some(Value::Null) => BotScriptMode::ExitCode,
        Some(Value::String(raw)) => match raw.trim() {
            "exit_code" | "exitCode" => BotScriptMode::ExitCode,
            "json_fan_out" | "jsonFanOut" => BotScriptMode::JsonFanOut,
            other => {
                return Err(format!(
                    "Invalid `precheck.mode` `{other}`; expected `exit_code` or `json_fan_out`."
                )
                .into());
            }
        },
        Some(_) => return Err("`precheck.mode` must be a string.".into()),
    };

    Ok(Some(BotAutomationPrecheck {
        command: command.to_string(),
        timeout_secs,
        cwd,
        mode,
    }))
}

impl BotMcpToolProvider {
    async fn handle_memory_forget(
        &self,
        parsed: ForgetMemoryArgs,
        grant: &BuiltinMcpGrant,
        ctx: &BotMcpContext,
    ) -> ToolResult {
        let entry = require_non_empty(&parsed.entry, "`entry` must be a non-empty string.")?;
        let result = self
            .service
            .forget_memory(ctx.bot_id.clone(), entry, Some(grant.chat_id.clone()))
            .await?;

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
        parsed: ItemAddArgs,
        grant: &BuiltinMcpGrant,
        ctx: &BotMcpContext,
    ) -> ToolResult {
        let title = require_non_empty(&parsed.title, "`title` must be a non-empty string.")?;
        let status = parsed.status.unwrap_or(BotItemStatus::Planned);
        let links = parse_links(parsed.links)?;

        let question = trim_non_empty(parsed.ask).map(|ask| BotItemQuestion {
            ask,
            options: parsed.options,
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
            .await?;

        Ok(json!({
            "number": item.number,
            "version": item.version,
            "item": item,
            "message": format!("Created Bot item #{} ({}).", item.number, item.status.as_str()),
        }))
    }

    async fn handle_item_update(&self, parsed: ItemUpdateArgs, ctx: &BotMcpContext) -> ToolResult {
        let number = require_positive(parsed.number, "number")?;

        let expected_version = parsed
            .expected_version
            .map(|val| require_positive(val, "expected_version"))
            .transpose()?;

        let append_links = parse_links(parsed.links)?;

        let wait_note = parsed.wait_note.map_or(FieldUpdate::Unchanged, |opt| {
            FieldUpdate::from_option(trim_non_empty(opt))
        });

        let question = if parsed.clear_question {
            FieldUpdate::Clear
        } else if let Some(ask) = parsed.ask {
            FieldUpdate::Set(BotItemQuestion {
                ask,
                options: parsed.options,
                answered_text: None,
                answered_at_ms: None,
            })
        } else {
            FieldUpdate::Unchanged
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
                status: parsed.status,
                wait_note,
                question,
                append_links,
                comment: parsed.comment,
                actor_type: BotActorType::Bot,
            })
            .await?;

        Ok(json!({
            "number": item.number,
            "version": item.version,
            "item": item,
            "message": format!("Updated Bot item #{} (status={}, version={}).", item.number, item.status.as_str(), item.version),
        }))
    }

    async fn handle_item_list(&self, parsed: ItemListArgs, ctx: &BotMcpContext) -> ToolResult {
        let limit = match parsed.limit {
            Some(val) => (require_positive(val, "limit")? as usize).min(MAX_ITEM_LIST_LIMIT),
            None => DEFAULT_ITEM_LIST_LIMIT,
        };

        let items = self
            .service
            .list_items(Some(ctx.bot_id.clone()), parsed.status, Some(limit))
            .await?;

        Ok(json!({
            "count": items.len(),
            "items": items,
        }))
    }

    async fn handle_item_show(&self, parsed: ItemShowArgs, ctx: &BotMcpContext) -> ToolResult {
        let number = require_positive(parsed.number, "number")?;

        let detail = self
            .service
            .get_item_detail(BotItemRef::Number {
                bot_id: ctx.bot_id.clone(),
                number,
            })
            .await?;

        Ok(json!({
            "item": detail.item,
            "events": detail.events,
        }))
    }

    async fn handle_automation_create(
        &self,
        parsed: AutomationCreateArgs,
        ctx: &BotMcpContext,
    ) -> ToolResult {
        let name = require_non_empty(&parsed.name, "`name` must be a non-empty string.")?;

        let prompt = match parsed.prompt {
            Some(raw) => raw.trim().to_string(),
            None => String::new(),
        };

        if prompt.is_empty() && parsed.pipeline.is_none() {
            return Err("`prompt` must be a non-empty string when `pipeline` is omitted.".into());
        }

        let target_mode = parsed
            .target_mode
            .as_ref()
            .map(parse_target_mode_arg)
            .transpose()?
            .unwrap_or_default();

        let precheck = parsed
            .precheck
            .as_ref()
            .map(parse_precheck_value)
            .transpose()?
            .flatten();

        let automation = self
            .service
            .create_automation(CreateBotAutomationRequest {
                bot_id: ctx.bot_id.clone(),
                name,
                prompt,
                schedule: parsed.schedule,
                timezone: parsed.timezone,
                target_mode,
                precheck,
                pipeline: parsed.pipeline,
                enabled: parsed.enabled.unwrap_or(true),
                missed_run_grace_ms: parsed.missed_run_grace_ms,
            })
            .await?;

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
        parsed: AutomationListArgs,
        ctx: &BotMcpContext,
    ) -> ToolResult {
        let automations = self
            .service
            .list_automations(
                Some(ctx.bot_id.clone()),
                parsed.include_disabled.unwrap_or(true),
            )
            .await?;

        Ok(json!({
            "count": automations.len(),
            "automations": automations,
        }))
    }

    async fn handle_automation_update(
        &self,
        parsed: AutomationUpdateArgs,
        ctx: &BotMcpContext,
    ) -> ToolResult {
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
            return Err(format!("Automation `{auto_id_raw}` not found for this Bot.").into());
        }

        if parsed.delete {
            let deleted = self.service.delete_automation(automation_id).await?;

            return Ok(json!({
                "deleted": deleted,
                "automationId": auto_id_raw,
            }));
        }

        let timezone = parsed
            .timezone
            .map_or(FieldUpdate::Unchanged, FieldUpdate::from_option);

        let target_mode = parsed
            .target_mode
            .as_ref()
            .map(parse_target_mode_arg)
            .transpose()?;

        let precheck = match parsed.precheck {
            None => FieldUpdate::Unchanged,
            Some(raw) => FieldUpdate::from_option(parse_precheck_value(&raw)?),
        };

        let pipeline = parsed
            .pipeline
            .map_or(FieldUpdate::Unchanged, FieldUpdate::from_option);

        let automation = self
            .service
            .update_automation(UpdateBotAutomationRequest {
                automation_id,
                name: parsed.name,
                prompt: parsed.prompt,
                schedule: parsed.schedule,
                timezone,
                target_mode,
                precheck,
                pipeline,
                enabled: parsed.enabled,
                missed_run_grace_ms: parsed.missed_run_grace_ms,
            })
            .await?;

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

        if ctx.is_worker_session || !ctx.mode.allows_any_tools() {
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
            tools.extend([
                build_tool::<ForgetMemoryArgs>(
                    BOT_MEMORY_FORGET_TOOL_NAME,
                    "Forget Bot Memory Entry",
                    "Remove or retire a matching entry from this Bot's MEMORY.md and record an undoable history entry. Use this instead of deleting lines directly from MEMORY.md.",
                    false,
                    true,
                ),
                build_tool::<ItemAddArgs>(
                    BOT_ITEM_ADD_TOOL_NAME,
                    "Create Bot Work Item",
                    "Create a tracked work item on this Bot's board. Returns its sequential `#number` and optimistic-lock `version`.",
                    false,
                    false,
                ),
                build_tool::<ItemUpdateArgs>(
                    BOT_ITEM_UPDATE_TOOL_NAME,
                    "Update Bot Work Item",
                    "Update an existing Bot work item by `#number`. Pass `status: \"needs_you\"` with `ask` (and optional `options`) to notify the owner for a decision.",
                    false,
                    false,
                ),
                build_tool::<AutomationCreateArgs>(
                    BOT_AUTOMATION_CREATE_TOOL_NAME,
                    "Create Bot Automation",
                    "Create a recurring scheduled automation or one-shot reminder owned by this Bot.",
                    false,
                    false,
                ),
                build_tool::<AutomationUpdateArgs>(
                    BOT_AUTOMATION_UPDATE_TOOL_NAME,
                    "Update Bot Automation",
                    "Pause, resume, edit, or delete an existing Bot automation by `automation_id`.",
                    false,
                    false,
                ),
            ]);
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

            if ctx.is_worker_session || !ctx.mode.allows_any_tools() {
                return None;
            }

            macro_rules! run {
                ($writes:expr, $handler:expr) => {
                    dispatch_tool(args, ctx, name, $writes, $handler).await
                };
            }

            let outcome = match name {
                BOT_MEMORY_FORGET_TOOL_NAME => {
                    run!(true, |p| self.handle_memory_forget(p, grant, ctx))
                }
                BOT_ITEM_ADD_TOOL_NAME => run!(true, |p| self.handle_item_add(p, grant, ctx)),
                BOT_ITEM_UPDATE_TOOL_NAME => run!(true, |p| self.handle_item_update(p, ctx)),
                BOT_ITEM_LIST_TOOL_NAME => run!(false, |p| self.handle_item_list(p, ctx)),
                BOT_ITEM_SHOW_TOOL_NAME => run!(false, |p| self.handle_item_show(p, ctx)),
                BOT_AUTOMATION_CREATE_TOOL_NAME => {
                    run!(true, |p| self.handle_automation_create(p, ctx))
                }
                BOT_AUTOMATION_LIST_TOOL_NAME => {
                    run!(false, |p| self.handle_automation_list(p, ctx))
                }
                BOT_AUTOMATION_UPDATE_TOOL_NAME => {
                    run!(true, |p| self.handle_automation_update(p, ctx))
                }
                _ => return None,
            };

            Some(match outcome {
                Ok(payload) => CallToolResult::structured(payload),
                Err(ToolError(message)) => CallToolResult::error(vec![ContentBlock::text(message)]),
            })
        })
    }
}
