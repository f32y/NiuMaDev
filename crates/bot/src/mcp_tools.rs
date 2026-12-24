//! Built-in MCP tool provider exposing Bot tools (`bot_memory_forget`, and later item and
//! automation tools) exclusively to grants with a `BotMcpContext`.

use std::sync::Arc;

use nmd_chat::agent_client::BoxFuture;
use nmd_chat::mcp::{BuiltinMcpGrant, BuiltinToolProvider};
use rmcp::model::{CallToolResult, ContentBlock, JsonObject, Tool, ToolAnnotations};
use serde_json::{Map, Value, json};

use crate::service::BotRuntimeService;

pub const BOT_MEMORY_FORGET_TOOL_NAME: &str = "bot_memory_forget";

/// Registers Bot-scoped MCP tools on `ChatRuntime`'s loopback `BuiltinMcpServer`.
pub struct BotMcpToolProvider {
    service: BotRuntimeService,
}

impl BotMcpToolProvider {
    pub fn new(service: BotRuntimeService) -> Self {
        Self { service }
    }
}

fn bot_memory_forget_tool_definition() -> Tool {
    let schema_value = json!({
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
    });

    let input_schema: JsonObject = match schema_value {
        Value::Object(map) => map,
        _ => JsonObject::new(),
    };

    let mut tool = Tool::new(
        BOT_MEMORY_FORGET_TOOL_NAME,
        "Remove or retire a matching entry from this Bot's MEMORY.md and record an undoable history entry. Use this instead of deleting lines directly from MEMORY.md.",
        Arc::new(input_schema),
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

impl BuiltinToolProvider for BotMcpToolProvider {
    fn list_tools(&self, grant: &BuiltinMcpGrant) -> Vec<Tool> {
        let Some(ctx) = grant.bot_context.as_ref() else {
            return Vec::new();
        };

        if !ctx.mode.allows_any_tools() {
            return Vec::new();
        }

        let mut tools = Vec::new();

        if ctx.mode.allows_writes() {
            tools.push(bot_memory_forget_tool_definition());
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

            if name != BOT_MEMORY_FORGET_TOOL_NAME {
                return None;
            }

            if !ctx.mode.allows_writes() {
                return Some(CallToolResult::error(vec![ContentBlock::text(
                    "bot_memory_forget is not allowed in read-only or reply-only mode.",
                )]));
            }

            let entry = args
                .get("entry")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty());

            let Some(entry) = entry else {
                return Some(CallToolResult::error(vec![ContentBlock::text(
                    "`entry` must be a non-empty string.",
                )]));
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
                Err(error) => Some(CallToolResult::error(vec![ContentBlock::text(
                    error.to_string(),
                )])),
            }
        })
    }
}
