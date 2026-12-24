export const REMOTE_PROTOCOL_MAJOR = 3;

export type RemoteDevicePlatform =
  | "ios"
  | "ipados"
  | "macos"
  | "windows"
  | "linux"
  | "web"
  | "other";

export type RemoteConnectionPath = "lan" | "relay" | "offline";

export type TransportType = "lan_wt" | "lan_ws" | "lan_wss" | "relay";

export type NetworkPreference = "auto" | "lan_only" | "relay_only";

export interface RemoteRelayHint {
  url: string;
  accessKey: string;
  fallbackUrls?: string[];
}

export function getRelayUrls(relay?: RemoteRelayHint | null): string[] {
  if (!relay) return [];

  const urls: string[] = [];
  const primary = relay.url.trim();

  if (primary) {
    urls.push(primary);
  }

  for (const fallback of relay.fallbackUrls ?? []) {
    const trimmed = fallback.trim();

    if (trimmed && !urls.includes(trimmed)) {
      urls.push(trimmed);
    }
  }

  return urls;
}

export interface RemoteClientHello {
  deviceName: string;
  platform: RemoteDevicePlatform;
  appVersion: string;
  protocolVersion: number;
  helloMs: number;
}

export interface RemoteHostHello {
  hostId: string;
  hostName: string;
  platform: RemoteDevicePlatform;
  appVersion: string;
  protocolVersion: number;
  lanAddresses: string[];
  lanWtCertHashes?: string[];
  lanWssUrls?: string[];
  relay?: RemoteRelayHint;
}

export interface PairingUriDto {
  hostId: string;
  hostPublicKeyB64: string;
  pskB64: string;
  hostName: string;
  lanAddresses: string[];
  lanWtCertHashes: string[];
  lanWssUrls: string[];
  relay?: RemoteRelayHint | null;
}

export interface PairedHostRecord {
  hostId: string;
  hostPublicKeyB64: string;
  hostName: string;
  platform: RemoteDevicePlatform;
  appVersion: string;
  lanAddresses: string[];
  lanWtCertHashes: string[];
  lanWssUrls: string[];
  manualLanAddresses: string[];
  relay?: RemoteRelayHint;
  networkPreference?: NetworkPreference;
  pairedAtMs: number;
  lastConnectedAtMs: number;
  lastSentHelloMs: number;
}

export type ProviderType = "antigravity" | "claude" | "codex" | "dsh" | "acp";

export interface RemoteProviderSummary {
  id: string;
  providerType: string;
  name: string;
  icon?: string;
  accentColor?: string;
  enabled: boolean;
}

export interface RemoteWorkspaceSummary {
  id: string;
  name: string;
  rootPath: string;
  defaultProviderId?: string;
  gitBranch?: string;
  updatedAtMs: number;
}

export type ChatPhase =
  | "idle"
  | "starting"
  | "replaying"
  | "ready"
  | "prompting"
  | "awaiting_permission"
  | "cancelling"
  | "auth_required"
  | "error"
  | "closed";

export type ChatLifecycle = "open" | "closed" | "archived";

export type ChatType = "main" | "side";

export interface RemoteChatSummary {
  chatId: string;
  workspaceId: string;
  providerId: string;
  title: string;
  customTitle?: string;
  lifecycle: ChatLifecycle;
  chatType: ChatType;
  parentChatId?: string;
  phase: ChatPhase;
  isHibernated: boolean;
  hasPendingPermission: boolean;
  hasPendingQuestion: boolean;
  hasPendingUrlElicitation: boolean;
  hasArtifactReview: boolean;
  hasUnread: boolean;
  activeSubagentCount: number;
  activeBgTaskCount: number;
  latestPreview?: string;
  planCompleted: number;
  planTotal: number;
  changedFilesCount: number;
  createdAtMs: number;
  updatedAtMs: number;
}

export type RemoteFeedBucket = "needs_you" | "working" | "unread" | "earlier";

export interface PermissionOption {
  optionId: string;
  name: string;
  optionType: "allow_once" | "allow_always" | "reject_once" | "reject_always" | "other";
  warning?: string;
}

export type RemoteFeedBlocker =
  | {
      kind: "permission";
      requestId: string;
      toolName: string;
      title: string;
      options: PermissionOption[];
    }
  | {
      kind: "question";
      requestId: string;
      title: string;
    }
  | {
      kind: "url_elicitation";
      requestId: string;
      displayHost: string;
      message: string;
    }
  | {
      kind: "artifact_review";
      artifactId: string;
      title: string;
    };

export interface RemoteFeedEntry {
  chat: RemoteChatSummary;
  workspaceName: string;
  providerName: string;
  bucket: RemoteFeedBucket;
  blocker?: RemoteFeedBlocker;
}

export type QuotaWindowType = "session" | "weekly" | "monthly" | "other";

export interface QuotaWindow {
  id: string;
  windowType: QuotaWindowType;
  label: string;
  group?: string | null;
  groupDescription?: string | null;
  usedPercent: number;
  resetsAtMs?: number | null;
  windowDurationMins?: number | null;
}

export type QuotaExtraUsage =
  | {
      unit: "currency";
      enabled: boolean;
      currencyCode: string;
      spent: number | null;
      limit: number | null;
      spentPercent: number | null;
      balance?: number | null;
      disabledReason?: string | null;
    }
  | {
      unit: "credits";
      enabled: boolean;
      balance: number | null;
      unlimited: boolean;
    };

export type ProviderQuotaStatus = "idle" | "fetching" | "ok" | "unavailable" | "error";

export type ProviderQuotaUnavailableReason =
  | "unsupported"
  | "not_signed_in"
  | "api_key"
  | "not_installed"
  | "disabled"
  | "probe_failed";

export type ProviderQuotaSource = "sdk" | "rpc" | "cli" | "live";

export interface ProviderQuotaSnapshot {
  providerId: string;
  providerType: ProviderType;
  status: ProviderQuotaStatus;
  source?: ProviderQuotaSource | null;
  planType?: string | null;
  email?: string | null;
  windows: QuotaWindow[];
  extraUsage?: QuotaExtraUsage | null;
  checkedAtMs: number;
  updatedAtMs: number | null;
  unavailableReason?: ProviderQuotaUnavailableReason | null;
  error?: string | null;
  retryAtMs?: number | null;
}

export interface RemoteHostInfo {
  hostId: string;
  hostName: string;
  platform: RemoteDevicePlatform;
  appVersion: string;
  protocolVersion: number;
  lanAddresses: string[];
  workspaces: RemoteWorkspaceSummary[];
  providers: RemoteProviderSummary[];
  providerQuotas?: ProviderQuotaSnapshot[];
  chats: RemoteChatSummary[];
}

export interface BlobRef {
  blobId: string;
  mediaType: string;
  byteLength: number;
}

export interface HtmlRenderRef {
  renderId: string;
  title?: string;
  byteLength?: number;
}

export interface FileReference {
  path: string;
  referenceType?: "file" | "directory";
  label?: string;
}

export interface ToolDiff {
  path: string;
  oldText?: string;
  newText?: string;
  changeType?: string;
  precomputed?: unknown;
}

export interface PermissionPrompt {
  permissionRequestId: string;
  toolCallId: string;
  title: string;
  toolType: string;
  isQuestion: boolean;
  rawInputPreview?: string;
  options: PermissionOption[];
  subagentId?: string;
  subagentLabel?: string;
}

export interface QuestionOption {
  id: string;
  label: string;
  description?: string;
  recommended?: boolean;
}

export interface QuestionField {
  id: string;
  header?: string;
  prompt: string;
  inputType: "single_select" | "multi_select" | "text" | "number" | "integer" | "boolean";
  options: QuestionOption[];
  required: boolean;
  allowOther: boolean;
  otherPlaceholder?: string;
  defaultValue?: string;
}

export interface QuestionPrompt {
  questionRequestId: string;
  source: string;
  toolCallId?: string;
  message?: string;
  questions: QuestionField[];
  subagentId?: string;
  subagentLabel?: string;
}

export interface UrlPrompt {
  elicitationRequestId: string;
  elicitationId: string;
  toolCallId?: string;
  message: string;
  url: string;
  displayHost: string;
  subagentId?: string;
  subagentLabel?: string;
}

export interface PlanStep {
  content: string;
  status: "pending" | "in_progress" | "completed";
  priority?: "low" | "medium" | "high";
}

export interface ConfigSelectOption {
  value: string;
  name: string;
  description?: string;
}

export interface ChatConfigOption {
  id: string;
  name: string;
  category?: string;
  currentValue: string;
  options?: ConfigSelectOption[];
  optionGroups?: Array<{ group: string; name: string; options: ConfigSelectOption[] }>;
}

export interface QueuedPromptItem {
  id: string;
  text: string;
  attachments: BlobRef[];
  references?: FileReference[];
  createdAtMs: number;
  editing?: boolean;
}

export interface ArtifactItem {
  id: string;
  turn: number;
  artifactId: string;
  artifactType: string;
  title: string;
  summary?: string;
  path?: string;
  requestFeedback: boolean;
  status: "active" | "awaiting_review" | "approved" | "dismissed";
  createdAtMs: number;
}

export interface SubagentSummary {
  subagentId: string;
  parentSubagentId?: string;
  turn: number;
  label: string;
  agentType?: string;
  model?: string;
  status: string;
  tokens?: number;
  toolCount?: number;
  lastMessage?: string;
  error?: string;
  canStop?: boolean;
  hasTranscript?: boolean;
}

export interface BackgroundTask {
  taskId: string;
  label: string;
  command?: string;
  status: string;
  exitCode?: number;
  summary?: string;
  error?: string;
  outputPreview?: string;
  canStop?: boolean;
}

export interface BackgroundTaskOutputChunk {
  channel: string;
  text: string;
  atMs?: number;
}

export interface BackgroundTaskOutputSnapshot {
  sessionId: string;
  taskId: string;
  summary: BackgroundTask;
  chunks: BackgroundTaskOutputChunk[];
  truncated: boolean;
  streaming: boolean;
}

export interface BackgroundTaskOutputDelta {
  sessionId: string;
  taskId: string;
  summary?: BackgroundTask;
  chunks: BackgroundTaskOutputChunk[];
  replace?: boolean;
  truncated?: boolean;
  streaming?: boolean;
}

export interface ViewSlots {
  phase: ChatPhase;
  title: string;
  configOptions: ChatConfigOption[];
  commands: Array<{ name: string; description: string; commandType?: string; argumentHint?: string }>;
  plan: PlanStep[];
  pendingPermissions: PermissionPrompt[];
  pendingQuestions?: QuestionPrompt[];
  pendingUrlElicitations?: UrlPrompt[];
  usage?: { usedTokens: number; windowTokens: number } | null;
  lastError?: string | null;
  supportsImages?: boolean;
  queuedPrompts?: QueuedPromptItem[];
  queuePausedReason?: "cancelled" | "error" | "manual";
  steeringMode?: string;
  subagents?: SubagentSummary[];
  backgroundTasks?: BackgroundTask[];
  latestPlanArtifact?: ArtifactItem;
  rewindCapabilities?: { conversation: boolean; files: boolean };
}

export interface FileDiffSummary {
  path: string;
  changeType: string;
  added: number;
  deleted: number;
  truncated: boolean;
  diff: ToolDiff;
}

export interface WorkStepEntry {
  kind: "thought" | "tool_call";
  item: Record<string, unknown>;
}

export type WebGroupedRow =
  | { kind: "user"; item: UserMessageItem }
  | { kind: "assistant"; item: AssistantMessageItem }
  | {
      kind: "work_group";
      id: string;
      turn: number;
      isStreaming: boolean;
      completedCount: number;
      failedCount: number;
      activePreview?: string | null;
      steps: WorkStepEntry[];
    }
  | { kind: "single_thought"; item: ThoughtItem }
  | { kind: "single_tool_call"; item: ToolCallItem }
  | {
      kind: "turn_diff_rollup";
      id: string;
      turn: number;
      totalAdded: number;
      totalDeleted: number;
      partial: boolean;
      files: FileDiffSummary[];
    }
  | { kind: "question_answer"; item: Record<string, unknown> }
  | { kind: "notice"; item: { id: string; turn: number; level: string; message: string } }
  | { kind: "turn_status"; item: { id: string; turn: number; status: string; durationMs: number } }
  | { kind: "subagent_group"; id: string; turn: number; items: Array<SubagentSummary & { id: string }> }
  | { kind: "background_task_group"; id: string; turn: number; items: Array<BackgroundTask & { id: string }> }
  | { kind: "artifact"; item: ArtifactItem }
  | { kind: "turn_divider"; id: string; turn: number };

export interface UserMessageItem {
  id: string;
  turn: number;
  text: string;
  attachments: BlobRef[];
  references?: FileReference[];
  createdAtMs: number;
}

export interface AssistantMessageItem {
  id: string;
  turn: number;
  text: string;
  images?: BlobRef[];
  streaming: boolean;
  createdAtMs: number;
}

export interface ThoughtItem {
  id: string;
  turn: number;
  text: string;
  streaming: boolean;
  createdAtMs: number;
}

export interface ToolCallItem {
  id: string;
  turn: number;
  toolCallId: string;
  name: string;
  title: string;
  toolType: string;
  status: string;
  locations: Array<{ path: string; line?: number }>;
  diffs?: ToolDiff[];
  images?: BlobRef[];
  htmlRender?: HtmlRenderRef;
  outputText?: string;
  exitCode?: number;
  createdAtMs: number;
}

export interface ChatRenderPayload {
  chatId: string;
  revision: number;
  startIndex: number;
  endIndex: number;
  totalItems: number;
  hasOlder: boolean;
  isHibernatedPreview: boolean;
  isLoading: boolean;
  errorMessage?: string | null;
  slots: ViewSlots;
  rows: WebGroupedRow[];
}

export interface DiffResultPayload {
  lines: Array<{
    lineType: "context" | "added" | "deleted" | "gap";
    oldLine?: number | null;
    newLine?: number | null;
    text: string;
  }>;
  unifiedPatch: string;
}

export interface OutlineEntry {
  itemId: string;
  seq: number;
  turn: number;
  userPreview: string;
  assistantPreview?: string | null;
  createdAtMs: number;
}

export interface ConversationOutline {
  sessionId: string;
  totalItems: number;
  entries: OutlineEntry[];
}

export interface RemoteBinaryTransferMeta {
  transferId: number;
  mediaType: string;
  byteLength: number;
  title?: string;
}

export type RemoteAttachResult =
  | { mode: "snapshot"; snapshot: Record<string, unknown> }
  | { mode: "catchup"; patches: Array<Record<string, unknown>>; currentRevision: number };

export type RemoteBlobPutResult =
  | { status: "already_present"; blob: BlobRef }
  | { status: "upload_ready"; transferId: number };

export type RemoteEvent =
  | { type: "host_ready"; info: RemoteHostInfo }
  | { type: "host_renamed"; hostName: string }
  | { type: "workspaces_changed"; workspaces: RemoteWorkspaceSummary[] }
  | { type: "providers_changed"; providers: RemoteProviderSummary[] }
  | { type: "provider_status"; status: Record<string, unknown> }
  | { type: "provider_quotas"; quotas: ProviderQuotaSnapshot[] }
  | { type: "chat_snapshot"; snapshot: Record<string, unknown> }
  | { type: "chat_patch"; patch: Record<string, unknown> }
  | { type: "chat_summary_changed"; summary: RemoteChatSummary }
  | { type: "chat_deleted"; chatId: string }
  | { type: "subagent_patch"; chatId: string; subagentId: string; patch: Record<string, unknown> }
  | { type: "subagent_summary_updated"; chatId: string; summary: SubagentSummary }
  | { type: "subagent_rebound"; chatId: string; oldId: string; newId: string }
  | { type: "background_task_output"; chatId: string; delta: BackgroundTaskOutputDelta };

export type RemoteControlMessage =
  | { kind: "request"; id: string; command: Record<string, unknown> }
  | {
      kind: "response";
      id: string;
      result:
        | { status: "ok"; data: unknown }
        | { status: "err"; error: { code: string; message: string } };
    }
  | { kind: "event"; event: RemoteEvent };

export function displayChatTitle(chat: RemoteChatSummary): string {
  const custom = chat.customTitle?.trim();
  if (custom) return custom;
  const title = chat.title.trim();
  if (title) return title;
  return "Untitled chat";
}

export function isRemoteVisibleChat(chat: RemoteChatSummary): boolean {
  return chat.chatType !== "side" && chat.lifecycle !== "closed";
}

export function isRemoteVisibleFeedEntry(entry: RemoteFeedEntry): boolean {
  return entry.chat.chatType !== "side" && entry.chat.lifecycle === "open";
}
