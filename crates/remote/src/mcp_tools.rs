//! Built-in MCP tool provider (`remote_*`) enabling local Agents and Bots to collaborate with
//! paired personal remote computers over existing Noise-encrypted v3 channels.

use std::future::Future;
use std::sync::Arc;

use nmd_base::id::{
    BotAutomationId, BotAutomationRunId, BotId, BotItemId, ChatId, DeviceId, ProviderId,
    SubagentId, TranscriptItemId, WorkspaceId,
};
use nmd_chat::agent_client::BoxFuture;
use nmd_chat::mcp::{BuiltinMcpGrant, BuiltinToolProvider};
use nmd_protocol::chat::{ChatSnapshot, TranscriptItem, derive_view_slots_activity};
use nmd_remote_core::protocol::{
    PromptSubmitIntent, RemoteCommand, RemoteDevicePlatform, RemoteItemDetailField,
};
use rmcp::model::{CallToolResult, ContentBlock, JsonObject, Tool, ToolAnnotations};
use schemars::{JsonSchema, schema_for};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::error::RemoteTransportError;

pub const REMOTE_LIST_PEERS_TOOL_NAME: &str = "remote_list_peers";
pub const REMOTE_SEARCH_CHATS_TOOL_NAME: &str = "remote_search_chats";
pub const REMOTE_FS_LIST_TOOL_NAME: &str = "remote_fs_list";
pub const REMOTE_FS_READ_TOOL_NAME: &str = "remote_fs_read";
pub const REMOTE_FS_WRITE_TOOL_NAME: &str = "remote_fs_write";
pub const REMOTE_GIT_STATUS_TOOL_NAME: &str = "remote_git_status";
pub const REMOTE_GIT_DIFF_TOOL_NAME: &str = "remote_git_diff";
pub const REMOTE_CHAT_CREATE_TOOL_NAME: &str = "remote_chat_create";
pub const REMOTE_CHAT_SEND_TOOL_NAME: &str = "remote_chat_send";
pub const REMOTE_CHAT_READ_TOOL_NAME: &str = "remote_chat_read";
pub const REMOTE_CHAT_READ_ITEM_TOOL_NAME: &str = "remote_chat_read_item";
pub const REMOTE_CHAT_READ_DIFF_TOOL_NAME: &str = "remote_chat_read_diff";
pub const REMOTE_BOT_LIST_TOOL_NAME: &str = "remote_bot_list";
pub const REMOTE_BOT_GET_DETAIL_TOOL_NAME: &str = "remote_bot_get_detail";
pub const REMOTE_BOT_TRIGGER_AUTOMATION_TOOL_NAME: &str = "remote_bot_trigger_automation";

const DEFAULT_READ_MESSAGES: usize = 20;
const MAX_READ_MESSAGES: usize = 80;

/// Compact peer snapshot exposed by `remote_list_peers`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteDelegationPeerInfo {
    pub host_id: DeviceId,
    pub host_name: String,
    pub platform: RemoteDevicePlatform,
    pub online: bool,
    pub connection_path: String,
    pub workspaces: Vec<RemoteDelegationWorkspaceRef>,
    pub providers: Vec<RemoteDelegationProviderRef>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteDelegationWorkspaceRef {
    pub id: WorkspaceId,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteDelegationProviderRef {
    pub id: ProviderId,
    pub name: String,
    pub enabled: bool,
}

/// Runtime backend bridging [`RemoteDelegationMcpProvider`] to active paired peer clients.
pub trait RemoteDelegationBackend: Send + Sync + 'static {
    fn list_peers(&self) -> Vec<RemoteDelegationPeerInfo>;

    fn request(
        &self,
        host_id: DeviceId,
        command: RemoteCommand,
    ) -> BoxFuture<'_, Result<Value, RemoteTransportError>>;
}

/// Registers the 15 `remote_*` cross-machine collaboration MCP tools on `BuiltinMcpServer`.
pub struct RemoteDelegationMcpProvider {
    backend: Arc<dyn RemoteDelegationBackend>,
}

impl RemoteDelegationMcpProvider {
    pub fn new(backend: Arc<dyn RemoteDelegationBackend>) -> Self {
        Self { backend }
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

impl From<RemoteTransportError> for ToolError {
    fn from(err: RemoteTransportError) -> Self {
        Self(err.to_string())
    }
}

#[derive(Deserialize, JsonSchema)]
struct ListPeersArgs {}

#[derive(Deserialize, JsonSchema)]
struct SearchChatsArgs {
    /// Target paired remote computer `hostId` (from `remote_list_peers`).
    #[serde(alias = "hostId")]
    host_id: String,
    /// Full-text search query.
    query: String,
    #[serde(default, alias = "workspaceId")]
    workspace_id: Option<String>,
    #[serde(default)]
    limit: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
struct FsListArgs {
    #[serde(alias = "hostId")]
    host_id: String,
    #[serde(alias = "workspaceId")]
    workspace_id: String,
    #[serde(default, alias = "relativePath")]
    relative_path: Option<String>,
    #[serde(default, alias = "showHidden")]
    show_hidden: Option<bool>,
    #[serde(default)]
    offset: Option<u32>,
    #[serde(default)]
    limit: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
struct FsReadArgs {
    #[serde(alias = "hostId")]
    host_id: String,
    #[serde(alias = "workspaceId")]
    workspace_id: String,
    #[serde(alias = "relativePath")]
    relative_path: String,
    #[serde(default, alias = "maxBytes")]
    max_bytes: Option<u32>,
    #[serde(default, alias = "offsetBytes")]
    offset_bytes: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
struct FsWriteArgs {
    #[serde(alias = "hostId")]
    host_id: String,
    #[serde(alias = "workspaceId")]
    workspace_id: String,
    #[serde(alias = "relativePath")]
    relative_path: String,
    content: String,
    #[serde(default, alias = "expectedSha256")]
    expected_sha256: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct GitStatusArgs {
    #[serde(alias = "hostId")]
    host_id: String,
    #[serde(alias = "workspaceId")]
    workspace_id: String,
    #[serde(default)]
    limit: Option<u32>,
    #[serde(default, alias = "includeNumstat")]
    include_numstat: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
struct GitDiffArgs {
    #[serde(alias = "hostId")]
    host_id: String,
    #[serde(alias = "workspaceId")]
    workspace_id: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    staged: Option<bool>,
    #[serde(default, alias = "maxBytes")]
    max_bytes: Option<u32>,
    #[serde(default, alias = "offsetBytes")]
    offset_bytes: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
struct ChatCreateArgs {
    #[serde(alias = "hostId")]
    host_id: String,
    #[serde(alias = "workspaceId")]
    workspace_id: String,
    #[serde(alias = "providerId")]
    provider_id: String,
    #[serde(default)]
    title: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct ChatSendArgs {
    #[serde(alias = "hostId")]
    host_id: String,
    #[serde(alias = "chatId")]
    chat_id: String,
    text: String,
    /// Delivery intent: `auto` (default), `queue`, or `steer`.
    #[serde(default)]
    intent: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct ChatReadArgs {
    #[serde(alias = "hostId")]
    host_id: String,
    #[serde(alias = "chatId")]
    chat_id: String,
    /// Maximum recent transcript messages to include (default 20, max 80).
    #[serde(default, alias = "maxMessages")]
    max_messages: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
struct ChatReadItemArgs {
    #[serde(alias = "hostId")]
    host_id: String,
    #[serde(alias = "chatId")]
    chat_id: String,
    /// Transcript item IDs returned by `remote_chat_read` to fetch in full.
    #[serde(alias = "itemIds")]
    item_ids: Vec<String>,
    /// Optional fields to fetch (`input`, `output`, `diffs`, `thought`, `text`). Empty fetches all.
    #[serde(default)]
    fields: Option<Vec<String>>,
    /// Optional subagent ID when reading items from a remote subagent stream.
    #[serde(default, alias = "subagentId")]
    subagent_id: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct ChatReadDiffArgs {
    #[serde(alias = "hostId")]
    host_id: String,
    #[serde(alias = "chatId")]
    chat_id: String,
    #[serde(alias = "itemId")]
    item_id: String,
    path: String,
    #[serde(default, alias = "includeFullTexts")]
    include_full_texts: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
struct BotListArgs {
    #[serde(alias = "hostId")]
    host_id: String,
}

#[derive(Deserialize, JsonSchema)]
struct BotGetDetailArgs {
    #[serde(alias = "hostId")]
    host_id: String,
    /// Bot ID to fetch L1 Bot detail (items, automations, recent runs).
    #[serde(default, alias = "botId")]
    bot_id: Option<String>,
    /// Optional L2 work item ID (`BotGetItemDetail`).
    #[serde(default, alias = "itemId")]
    item_id: Option<String>,
    /// Optional L2 automation ID (`BotGetAutomationDetail`).
    #[serde(default, alias = "automationId")]
    automation_id: Option<String>,
    /// Optional L2 automation run ID (`BotGetRunDetail`).
    #[serde(default, alias = "runId")]
    run_id: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct BotTriggerAutomationArgs {
    #[serde(alias = "hostId")]
    host_id: String,
    #[serde(alias = "automationId")]
    automation_id: String,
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
    grant: &BuiltinMcpGrant,
    name: &str,
    writes: bool,
    handler: F,
) -> ToolResult
where
    A: DeserializeOwned,
    F: FnOnce(A) -> Fut,
    Fut: Future<Output = ToolResult>,
{
    if writes
        && let Some(ctx) = grant.bot_context.as_ref()
        && !ctx.mode.allows_writes()
    {
        return Err(format!("{name} is not allowed in read-only or reply-only mode.").into());
    }

    let parsed: A = serde_json::from_value(Value::Object(args))
        .map_err(|err| format!("Invalid arguments: {err}"))?;

    handler(parsed).await
}

fn require_non_empty(raw: &str, field: &str) -> ToolResult<String> {
    let trimmed = raw.trim();

    if trimmed.is_empty() {
        Err(format!("`{field}` must not be empty.").into())
    } else {
        Ok(trimmed.to_string())
    }
}

fn project_chat_snapshot(snapshot: &ChatSnapshot, max_messages: usize) -> Value {
    let mut messages = Vec::new();

    for item in snapshot.items.iter().rev() {
        if messages.len() >= max_messages {
            break;
        }

        let entry = match item {
            TranscriptItem::UserMessage(msg) => {
                let mut obj = Map::new();
                obj.insert("itemId".into(), json!(msg.id));
                obj.insert("role".into(), json!("user"));
                obj.insert("text".into(), json!(msg.text));

                if msg.text_omitted {
                    obj.insert("textOmitted".into(), json!(true));
                }
                if let Some(bytes) = msg.text_bytes {
                    obj.insert("textBytes".into(), json!(bytes));
                }

                Some(Value::Object(obj))
            }
            TranscriptItem::AssistantMessage(msg) => {
                let mut obj = Map::new();
                obj.insert("itemId".into(), json!(msg.id));
                obj.insert("role".into(), json!("assistant"));
                obj.insert("text".into(), json!(msg.text));

                if msg.text_omitted {
                    obj.insert("textOmitted".into(), json!(true));
                }
                if let Some(bytes) = msg.text_bytes {
                    obj.insert("textBytes".into(), json!(bytes));
                }

                Some(Value::Object(obj))
            }
            TranscriptItem::Notice(notice) => Some(json!({
                "itemId": notice.id,
                "role": "notice",
                "text": notice.message,
            })),
            TranscriptItem::ToolCall(tool) => {
                let mut obj = Map::new();
                obj.insert("itemId".into(), json!(tool.id));
                obj.insert("role".into(), json!("tool"));
                obj.insert("title".into(), json!(tool.title));
                obj.insert("status".into(), json!(format!("{:?}", tool.status)));

                if tool.input_omitted {
                    obj.insert("inputOmitted".into(), json!(true));
                }
                if let Some(bytes) = tool.input_bytes {
                    obj.insert("inputBytes".into(), json!(bytes));
                }
                if tool.output_omitted {
                    obj.insert("outputOmitted".into(), json!(true));
                }
                if let Some(bytes) = tool.output_bytes {
                    obj.insert("outputBytes".into(), json!(bytes));
                }

                if let Some(diffs) = tool.diffs.as_ref()
                    && !diffs.is_empty()
                {
                    let paths: Vec<&str> = diffs.iter().map(|d| d.path.as_str()).collect();
                    obj.insert("diffPaths".into(), json!(paths));
                }

                Some(Value::Object(obj))
            }
            _ => None,
        };

        if let Some(val) = entry {
            messages.push(val);
        }
    }

    messages.reverse();

    let activity = derive_view_slots_activity(&snapshot.slots);

    json!({
        "chatId": snapshot.chat_id,
        "totalItems": snapshot.cursor.total_items,
        "revision": snapshot.cursor.revision,
        "phase": snapshot.slots.phase,
        "hasPendingPermission": activity.has_pending_permission,
        "hasPendingQuestion": activity.has_pending_question,
        "hasPendingUrlElicitation": activity.has_pending_url_elicitation,
        "messages": messages,
    })
}

impl RemoteDelegationMcpProvider {
    async fn send_rpc(&self, host_id: &str, command: RemoteCommand) -> ToolResult {
        let hid = DeviceId::from(require_non_empty(host_id, "host_id")?);
        Ok(self.backend.request(hid, command).await?)
    }

    async fn handle_list_peers(&self, _args: ListPeersArgs) -> ToolResult {
        let peers = self.backend.list_peers();
        Ok(json!({ "peers": peers }))
    }

    async fn handle_search_chats(&self, args: SearchChatsArgs) -> ToolResult {
        let query = require_non_empty(&args.query, "query")?;

        self.send_rpc(
            &args.host_id,
            RemoteCommand::ChatsSearch {
                query,
                workspace_id: args.workspace_id.map(WorkspaceId::from),
                limit: args.limit,
            },
        )
        .await
    }

    async fn handle_fs_list(&self, args: FsListArgs) -> ToolResult {
        let ws = require_non_empty(&args.workspace_id, "workspace_id")?;

        self.send_rpc(
            &args.host_id,
            RemoteCommand::FsListDir {
                workspace_id: WorkspaceId::from(ws),
                relative_path: args.relative_path,
                show_hidden: args.show_hidden,
                offset: args.offset,
                limit: args.limit,
            },
        )
        .await
    }

    async fn handle_fs_read(&self, args: FsReadArgs) -> ToolResult {
        let ws = require_non_empty(&args.workspace_id, "workspace_id")?;
        let rel = require_non_empty(&args.relative_path, "relative_path")?;

        self.send_rpc(
            &args.host_id,
            RemoteCommand::FsReadText {
                workspace_id: WorkspaceId::from(ws),
                relative_path: rel,
                max_bytes: args.max_bytes,
                offset_bytes: args.offset_bytes,
            },
        )
        .await
    }

    async fn handle_fs_write(&self, args: FsWriteArgs) -> ToolResult {
        let ws = require_non_empty(&args.workspace_id, "workspace_id")?;
        let rel = require_non_empty(&args.relative_path, "relative_path")?;

        self.send_rpc(
            &args.host_id,
            RemoteCommand::FsWriteText {
                workspace_id: WorkspaceId::from(ws),
                relative_path: rel,
                content: args.content,
                expected_sha256: args.expected_sha256,
            },
        )
        .await
    }

    async fn handle_git_status(&self, args: GitStatusArgs) -> ToolResult {
        let ws = require_non_empty(&args.workspace_id, "workspace_id")?;

        self.send_rpc(
            &args.host_id,
            RemoteCommand::WorkspaceGitStatus {
                workspace_id: WorkspaceId::from(ws),
                limit: args.limit,
                include_numstat: args.include_numstat,
            },
        )
        .await
    }

    async fn handle_git_diff(&self, args: GitDiffArgs) -> ToolResult {
        let ws = require_non_empty(&args.workspace_id, "workspace_id")?;

        self.send_rpc(
            &args.host_id,
            RemoteCommand::WorkspaceGitDiff {
                workspace_id: WorkspaceId::from(ws),
                path: args.path,
                staged: args.staged,
                max_bytes: args.max_bytes,
                offset_bytes: args.offset_bytes,
            },
        )
        .await
    }

    async fn handle_chat_create(&self, args: ChatCreateArgs) -> ToolResult {
        let ws = require_non_empty(&args.workspace_id, "workspace_id")?;
        let pid = require_non_empty(&args.provider_id, "provider_id")?;

        self.send_rpc(
            &args.host_id,
            RemoteCommand::ChatCreate {
                workspace_id: WorkspaceId::from(ws),
                provider_id: ProviderId::from(pid),
                title: args.title,
            },
        )
        .await
    }

    async fn handle_chat_send(&self, args: ChatSendArgs) -> ToolResult {
        let cid = require_non_empty(&args.chat_id, "chat_id")?;
        let text = require_non_empty(&args.text, "text")?;

        let intent = match args
            .intent
            .as_deref()
            .map(str::trim)
            .unwrap_or("auto")
            .to_ascii_lowercase()
            .as_str()
        {
            "" | "auto" => PromptSubmitIntent::Auto,
            "queue" => PromptSubmitIntent::Queue,
            "steer" => PromptSubmitIntent::Steer,
            other => {
                return Err(format!(
                    "Unsupported intent `{other}`; expected auto, queue, or steer."
                )
                .into());
            }
        };

        self.send_rpc(
            &args.host_id,
            RemoteCommand::PromptSubmit {
                chat_id: ChatId::from(cid),
                text,
                attachments: Vec::new(),
                references: Vec::new(),
                intent,
            },
        )
        .await
    }

    async fn handle_chat_read(&self, args: ChatReadArgs) -> ToolResult {
        let cid = require_non_empty(&args.chat_id, "chat_id")?;
        let max_messages = args.max_messages.map_or(DEFAULT_READ_MESSAGES, |n| {
            (n as usize).clamp(1, MAX_READ_MESSAGES)
        });

        let val = self
            .send_rpc(
                &args.host_id,
                RemoteCommand::ChatGetCachedView {
                    chat_id: ChatId::from(cid),
                    page_size: Some(max_messages as u32),
                },
            )
            .await?;

        let snapshot: ChatSnapshot = serde_json::from_value(val)
            .map_err(|err| format!("Failed to decode remote chat snapshot: {err}"))?;

        Ok(project_chat_snapshot(&snapshot, max_messages))
    }

    async fn handle_chat_read_item(&self, args: ChatReadItemArgs) -> ToolResult {
        let cid = require_non_empty(&args.chat_id, "chat_id")?;

        if args.item_ids.is_empty() {
            return Err("`item_ids` must contain at least one item ID.".into());
        }

        let mut fields = Vec::new();

        for raw in args.fields.unwrap_or_default() {
            let Some(parsed) = RemoteItemDetailField::parse(&raw) else {
                return Err(format!(
                    "Unsupported field `{raw}`; expected input, output, diffs, thought, or text."
                )
                .into());
            };

            fields.push(parsed);
        }

        let item_ids = args
            .item_ids
            .into_iter()
            .map(TranscriptItemId::from)
            .collect();

        let command = if let Some(sub_id) = args
            .subagent_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            RemoteCommand::SubagentGetItemDetails {
                chat_id: ChatId::from(cid),
                subagent_id: SubagentId::from(sub_id),
                item_ids,
                fields,
            }
        } else {
            RemoteCommand::ChatGetItemDetails {
                chat_id: ChatId::from(cid),
                item_ids,
                fields,
            }
        };

        let details = self.send_rpc(&args.host_id, command).await?;

        Ok(json!({ "items": details }))
    }

    async fn handle_chat_read_diff(&self, args: ChatReadDiffArgs) -> ToolResult {
        let cid = require_non_empty(&args.chat_id, "chat_id")?;
        let item_id = require_non_empty(&args.item_id, "item_id")?;
        let path = require_non_empty(&args.path, "path")?;

        self.send_rpc(
            &args.host_id,
            RemoteCommand::ChatGetToolDiff {
                chat_id: ChatId::from(cid),
                item_id: TranscriptItemId::from(item_id),
                path,
                include_full_texts: args.include_full_texts.unwrap_or(false),
            },
        )
        .await
    }

    async fn handle_bot_list(&self, args: BotListArgs) -> ToolResult {
        self.send_rpc(&args.host_id, RemoteCommand::BotList).await
    }

    async fn handle_bot_get_detail(&self, args: BotGetDetailArgs) -> ToolResult {
        if let Some(item_id) = args
            .item_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return self
                .send_rpc(
                    &args.host_id,
                    RemoteCommand::BotGetItemDetail {
                        item_id: BotItemId::from(item_id),
                    },
                )
                .await;
        }

        if let Some(automation_id) = args
            .automation_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return self
                .send_rpc(
                    &args.host_id,
                    RemoteCommand::BotGetAutomationDetail {
                        automation_id: BotAutomationId::from(automation_id),
                    },
                )
                .await;
        }

        if let Some(run_id) = args
            .run_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return self
                .send_rpc(
                    &args.host_id,
                    RemoteCommand::BotGetRunDetail {
                        run_id: BotAutomationRunId::from(run_id),
                    },
                )
                .await;
        }

        let bot_id = require_non_empty(args.bot_id.as_deref().unwrap_or(""), "bot_id")?;

        self.send_rpc(
            &args.host_id,
            RemoteCommand::BotGetDetail {
                bot_id: BotId::from(bot_id),
            },
        )
        .await
    }

    async fn handle_bot_trigger_automation(&self, args: BotTriggerAutomationArgs) -> ToolResult {
        let aid = require_non_empty(&args.automation_id, "automation_id")?;

        self.send_rpc(
            &args.host_id,
            RemoteCommand::BotRunAutomationNow {
                automation_id: BotAutomationId::from(aid),
            },
        )
        .await
    }
}

impl BuiltinToolProvider for RemoteDelegationMcpProvider {
    fn list_tools(&self, grant: &BuiltinMcpGrant) -> Vec<Tool> {
        if self.backend.list_peers().is_empty() {
            return Vec::new();
        }

        let allows_writes = grant
            .bot_context
            .as_ref()
            .is_none_or(|ctx| ctx.mode.allows_writes());

        let mut tools = vec![
            build_tool::<ListPeersArgs>(
                REMOTE_LIST_PEERS_TOOL_NAME,
                "List Paired Remote Computers",
                "List paired personal computers with online status, connection path, workspaces, and providers.",
                true,
                true,
            ),
            build_tool::<SearchChatsArgs>(
                REMOTE_SEARCH_CHATS_TOOL_NAME,
                "Search Remote Chats",
                "Run full-text search across conversations on a paired remote computer.",
                true,
                true,
            ),
            build_tool::<FsListArgs>(
                REMOTE_FS_LIST_TOOL_NAME,
                "List Remote Workspace Directory",
                "List files and folders inside a workspace on a paired remote computer.",
                true,
                true,
            ),
            build_tool::<FsReadArgs>(
                REMOTE_FS_READ_TOOL_NAME,
                "Read Remote Workspace File",
                "Read a UTF-8 text file inside a workspace on a paired remote computer, returning text and SHA-256.",
                true,
                true,
            ),
            build_tool::<GitStatusArgs>(
                REMOTE_GIT_STATUS_TOOL_NAME,
                "Remote Workspace Git Status",
                "Inspect the Git branch, ahead/behind counts, and changed files in a remote workspace.",
                true,
                true,
            ),
            build_tool::<GitDiffArgs>(
                REMOTE_GIT_DIFF_TOOL_NAME,
                "Remote Workspace Git Diff",
                "Inspect working-tree or staged Git diff for a file or repository in a remote workspace.",
                true,
                true,
            ),
            build_tool::<ChatReadArgs>(
                REMOTE_CHAT_READ_TOOL_NAME,
                "Read Remote Chat Transcript",
                "Fetch recent L1 messages and live status from a remote conversation. Use `remote_chat_read_item` or `remote_chat_read_diff` when fields are omitted.",
                true,
                true,
            ),
            build_tool::<ChatReadItemArgs>(
                REMOTE_CHAT_READ_ITEM_TOOL_NAME,
                "Read Remote Chat Item Details",
                "Fetch full L2 text, tool input/output, thoughts, or diffs for specific `itemIds` returned by `remote_chat_read`.",
                true,
                true,
            ),
            build_tool::<ChatReadDiffArgs>(
                REMOTE_CHAT_READ_DIFF_TOOL_NAME,
                "Read Remote Tool Diff",
                "Fetch full L2 diff hunks for a specific file path in a remote tool call item.",
                true,
                true,
            ),
            build_tool::<BotListArgs>(
                REMOTE_BOT_LIST_TOOL_NAME,
                "List Remote Bots",
                "List persistent Bots configured on a paired remote computer.",
                true,
                true,
            ),
            build_tool::<BotGetDetailArgs>(
                REMOTE_BOT_GET_DETAIL_TOOL_NAME,
                "Get Remote Bot Detail",
                "Fetch Bot overview (`botId`) or L2 full detail for a specific Bot work item (`itemId`), automation (`automationId`), or run (`runId`).",
                true,
                true,
            ),
        ];

        if allows_writes {
            tools.extend([
                build_tool::<FsWriteArgs>(
                    REMOTE_FS_WRITE_TOOL_NAME,
                    "Write Remote Workspace File",
                    "Write UTF-8 text to a file inside a remote workspace with optional expectedSha256 conflict protection.",
                    false,
                    true,
                ),
                build_tool::<ChatCreateArgs>(
                    REMOTE_CHAT_CREATE_TOOL_NAME,
                    "Create Remote Chat",
                    "Create a new agent conversation on a paired remote computer in a specific workspace and provider.",
                    false,
                    false,
                ),
                build_tool::<ChatSendArgs>(
                    REMOTE_CHAT_SEND_TOOL_NAME,
                    "Send Prompt to Remote Chat",
                    "Submit a prompt to an existing conversation on a paired remote computer.",
                    false,
                    false,
                ),
                build_tool::<BotTriggerAutomationArgs>(
                    REMOTE_BOT_TRIGGER_AUTOMATION_TOOL_NAME,
                    "Trigger Remote Bot Automation",
                    "Trigger an existing Bot automation on a paired remote computer immediately.",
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
            macro_rules! run {
                ($writes:expr, $handler:expr) => {
                    dispatch_tool(args, grant, name, $writes, $handler).await
                };
            }

            let outcome = match name {
                REMOTE_LIST_PEERS_TOOL_NAME => run!(false, |p| self.handle_list_peers(p)),
                REMOTE_SEARCH_CHATS_TOOL_NAME => run!(false, |p| self.handle_search_chats(p)),
                REMOTE_FS_LIST_TOOL_NAME => run!(false, |p| self.handle_fs_list(p)),
                REMOTE_FS_READ_TOOL_NAME => run!(false, |p| self.handle_fs_read(p)),
                REMOTE_FS_WRITE_TOOL_NAME => run!(true, |p| self.handle_fs_write(p)),
                REMOTE_GIT_STATUS_TOOL_NAME => run!(false, |p| self.handle_git_status(p)),
                REMOTE_GIT_DIFF_TOOL_NAME => run!(false, |p| self.handle_git_diff(p)),
                REMOTE_CHAT_CREATE_TOOL_NAME => run!(true, |p| self.handle_chat_create(p)),
                REMOTE_CHAT_SEND_TOOL_NAME => run!(true, |p| self.handle_chat_send(p)),
                REMOTE_CHAT_READ_TOOL_NAME => run!(false, |p| self.handle_chat_read(p)),
                REMOTE_CHAT_READ_ITEM_TOOL_NAME => run!(false, |p| self.handle_chat_read_item(p)),
                REMOTE_CHAT_READ_DIFF_TOOL_NAME => run!(false, |p| self.handle_chat_read_diff(p)),
                REMOTE_BOT_LIST_TOOL_NAME => run!(false, |p| self.handle_bot_list(p)),
                REMOTE_BOT_GET_DETAIL_TOOL_NAME => run!(false, |p| self.handle_bot_get_detail(p)),
                REMOTE_BOT_TRIGGER_AUTOMATION_TOOL_NAME => {
                    run!(true, |p| self.handle_bot_trigger_automation(p))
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
