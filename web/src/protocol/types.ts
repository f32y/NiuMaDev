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
  temporary?: boolean;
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
  title: string;
  height: number;
  byteLength: number;
}

export type FileReferenceType = "file" | "directory";

export interface FileReference {
  relativePath: string;
  absolutePath: string;
  referenceType: FileReferenceType;
}

export type ToolDiffChangeType = "added" | "edited" | "deleted";

export interface ToolDiffHunk {
  oldStart: number;
  oldCount: number;
  newStart: number;
  newCount: number;
  omittedBefore?: number;
  lines: string[];
}

export interface PrecomputedToolDiff {
  added: number;
  deleted: number;
  contentHash: string;
  hunks: ToolDiffHunk[];
}

export interface ToolDiff {
  path: string;
  oldText?: string;
  newText: string;
  changeType?: ToolDiffChangeType;
  truncated?: boolean;
  precomputed?: PrecomputedToolDiff;
}

export interface McpPermissionTarget {
  serverName: string;
  toolName?: string;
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
  mcpTarget?: McpPermissionTarget;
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
  otherFieldId?: string;
  otherPlaceholder?: string;
  defaultValue?: string;
  minLength?: number;
  minItems?: number;
  maxItems?: number;
}

export type QuestionPromptDeliveryMode = "blocking" | "optional" | "async";

export interface AsyncQuestionAttachment {
  messageId: string;
  questions: QuestionField[];
}

export interface QuestionPrompt {
  questionRequestId: string;
  source: "elicitation_form" | "async_message" | string;
  deliveryMode?: QuestionPromptDeliveryMode;
  sourceMessageId?: string;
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

export type ChatConfigOptionCategory = "mode" | "model" | "thought_level" | "other";

export type ChatConfigOptionType = "select" | "boolean";

export interface ConfigSelectOption {
  value: string;
  name: string;
  description?: string;
  isCustom?: boolean;
  isFavorite?: boolean;
  isElevatedPermission?: boolean;
}

export interface ChatConfigOption {
  id: string;
  name: string;
  optionCategory: ChatConfigOptionCategory;
  category?: string;
  description?: string;
  type: ChatConfigOptionType;
  currentValue: string;
  options: ConfigSelectOption[];
}

export interface SlashCommand {
  name: string;
  description: string;
  commandType: "command" | "skill";
  argumentHint?: string;
  path?: string;
}

export interface TokenUsageBreakdown {
  totalTokens: number;
  inputTokens?: number;
  cacheReadInputTokens?: number;
  cacheWriteInputTokens?: number;
  outputTokens?: number;
  reasoningOutputTokens?: number;
}

export interface ScopedTokenUsage {
  scope: "thread" | "lastTurn";
  breakdown: TokenUsageBreakdown;
}

export interface ContextUsage {
  usedTokens: number;
  windowTokens: number;
  current?: TokenUsageBreakdown;
  cumulative?: ScopedTokenUsage;
}

export interface ContextSegment {
  label: string;
  tokens: number;
  color?: string;
  deferred?: boolean;
}

export interface ContextComposition {
  segments: ContextSegment[];
  usedTokens: number;
  maxTokens?: number;
  rawMaxTokens?: number;
  autoCompactThreshold?: number;
}

export interface ChatSessionStats {
  turns: number;
  steps: number;
  modelMs: number;
  toolMs: number;
  decodeTokens?: number;
  decodeMs?: number;
}

export interface ChatTurnMetrics {
  turn: number;
  ttftMs: number | null;
  apiTtftMs?: number;
  cacheHitRate: number | null;
  cachedReadTokens?: number;
  cacheWriteTokens?: number;
  totalInputTokens?: number;
  outputTokens: number | null;
  generationMs: number | null;
  tokensPerSec: number | null;
  tokensPerSecEstimated: boolean;
  streaming: boolean;
  updatedAtMs: number;
}

export interface QueuedPromptItem {
  id: string;
  text: string;
  asyncQuestionMessageId?: string;
  attachments: BlobRef[];
  references?: FileReference[];
  createdAtMs: number;
  editing?: boolean;
}

export type ArtifactType = "plan" | "document" | "other";

export type ArtifactStatus = "draft" | "awaiting_review" | "approved" | "dismissed";

export interface ArtifactItem {
  id: string;
  turn: number;
  artifactId: string;
  artifactType: ArtifactType;
  title: string;
  summary?: string;
  path?: string;
  requestFeedback: boolean;
  status: ArtifactStatus;
  createdAtMs: number;
}

export type SubagentStatus =
  | "pending"
  | "running"
  | "idle"
  | "completed"
  | "failed"
  | "stopped"
  | "unknown";

export interface SubagentOperation {
  toolName: string;
  summary?: string;
}

export interface SubagentSummary {
  subagentId: string;
  parentSubagentId?: string;
  turn: number;
  label: string;
  agentType?: string;
  model?: string;
  effort?: string;
  status: SubagentStatus;
  startedAtMs: number;
  settledAtMs?: number;
  tokens?: number;
  toolCount?: number;
  currentOperation?: SubagentOperation;
  lastMessage?: string;
  error?: string;
  isBackground: boolean;
  canStop: boolean;
  hasTranscript: boolean;
}

export type BackgroundTaskType = "command" | "workflow" | "monitor" | "unknown";

export type BackgroundTaskStatus =
  | "pending"
  | "running"
  | "stopping"
  | "completed"
  | "failed"
  | "stopped"
  | "unknown";

export interface BackgroundTaskResourceLink {
  name: string;
  uri: string;
  title?: string;
  description?: string;
}

export interface BackgroundTask {
  taskId: string;
  groupId: string;
  turn: number;
  taskType: BackgroundTaskType;
  label: string;
  command?: string;
  cwd?: string;
  status: BackgroundTaskStatus;
  startedAtMs: number;
  settledAtMs?: number;
  durationMs?: number;
  exitCode?: number;
  progress?: string;
  summary?: string;
  error?: string;
  outputPreview?: string;
  outputFile?: string;
  resourceLinks?: BackgroundTaskResourceLink[];
  parentToolCallId?: string;
  parentSubagentId?: string;
  canStop?: boolean;
  hasOutput?: boolean;
  isDaemon?: boolean;
}

export type BackgroundTaskOutputChannel = "stdout" | "stderr" | "log";

export interface BackgroundTaskOutputChunk {
  text: string;
  channel?: BackgroundTaskOutputChannel;
  atMs?: number;
  gapBefore?: boolean;
}

export interface BackgroundTaskOutputSnapshot {
  sessionId: string;
  taskId: string;
  summary: BackgroundTask;
  chunks: BackgroundTaskOutputChunk[];
  truncated: boolean;
  streaming: boolean;
  canRefresh?: boolean;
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
  commands: SlashCommand[];
  plan: PlanStep[];
  pendingPermissions: PermissionPrompt[];
  pendingQuestions?: QuestionPrompt[];
  pendingUrlElicitations?: UrlPrompt[];
  usage?: ContextUsage | null;
  contextComposition?: ContextComposition;
  sessionStats?: ChatSessionStats;
  turnMetrics?: ChatTurnMetrics;
  lastError?: string | null;
  supportsImages?: boolean;
  queuedPrompts?: QueuedPromptItem[];
  queuePausedReason?: "cancelled" | "error" | "manual";
  steeringMode?: "prompt_inject" | "extension" | "cancel_restart";
  activeTurnStartedAtMs?: number;
  lastModelActivityAtMs?: number;
  subagents?: SubagentSummary[];
  backgroundTasks?: BackgroundTask[];
  latestPlanArtifact?: ArtifactItem;
  canBackgroundTools?: boolean;
  rewindCapabilities?: { conversation: boolean; files: boolean };
}

export interface FileDiffSummary {
  path: string;
  changeType: ToolDiffChangeType;
  added: number;
  deleted: number;
  truncated: boolean;
  diff: ToolDiff;
}

export type WorkStepEntry =
  | { kind: "thought"; item: ThoughtItem }
  | { kind: "tool_call"; item: ToolCallItem };

export interface QuestionAnswerReceiptEntry {
  question: string;
  answer: string;
  skipped?: boolean;
}

export interface QuestionAnswerItem {
  id: string;
  turn: number;
  requestType: "form" | "url";
  title?: string;
  entries: QuestionAnswerReceiptEntry[];
  outcome: "answered" | "accepted" | "declined" | "cancelled";
  url?: string;
  displayHost?: string;
  elicitationId?: string;
  completedAtMs?: number;
  createdAtMs: number;
}

export interface NoticeItem {
  id: string;
  turn: number;
  level: "info" | "warning" | "error";
  noticeType?: "general" | "context_compacted";
  message: string;
  createdAtMs: number;
}

export interface TurnStatusItem {
  id: string;
  turn: number;
  status: "completed" | "cancelled" | "error";
  startedAtMs: number;
  endedAtMs: number;
  durationMs: number;
  plan?: PlanStep[];
  createdAtMs: number;
}

export interface SubagentItem extends SubagentSummary {
  id: string;
  createdAtMs: number;
}

export interface BackgroundTaskItem {
  id: string;
  turn: number;
  taskId: string;
  groupId: string;
  taskType: BackgroundTaskType;
  label: string;
  command?: string;
  cwd?: string;
  status: BackgroundTaskStatus;
  startedAtMs: number;
  settledAtMs?: number;
  durationMs?: number;
  exitCode?: number;
  progress?: string;
  summary?: string;
  error?: string;
  outputPreview?: string;
  outputFile?: string;
  resourceLinks?: BackgroundTaskResourceLink[];
  parentToolCallId?: string;
  parentSubagentId?: string;
  canStop?: boolean;
  hasOutput?: boolean;
  createdAtMs: number;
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
  | { kind: "question_answer"; item: QuestionAnswerItem }
  | { kind: "notice"; item: NoticeItem }
  | { kind: "turn_status"; item: TurnStatusItem }
  | { kind: "subagent_group"; id: string; turn: number; items: SubagentItem[] }
  | { kind: "background_task_group"; id: string; turn: number; items: BackgroundTaskItem[] }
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
  asyncQuestions?: AsyncQuestionAttachment;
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
  inputText?: string;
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

export function isChatPhaseWorking(phase?: ChatPhase | null): boolean {
  return (
    phase === "starting" ||
    phase === "replaying" ||
    phase === "prompting" ||
    phase === "awaiting_permission" ||
    phase === "cancelling"
  );
}

export function isChatSummaryWorking(chat: RemoteChatSummary): boolean {
  return (
    (!chat.isHibernated && isChatPhaseWorking(chat.phase)) ||
    chat.activeSubagentCount > 0 ||
    chat.activeBgTaskCount > 0
  );
}

export function doesChatSummaryNeedAttention(chat: RemoteChatSummary): boolean {
  return (
    chat.hasPendingPermission ||
    chat.hasPendingQuestion ||
    chat.hasPendingUrlElicitation ||
    chat.hasArtifactReview ||
    chat.phase === "awaiting_permission"
  );
}

export function isBackgroundTaskActive(status: string): boolean {
  return status === "pending" || status === "running" || status === "stopping";
}

export function mergeQuestionAnswers(
  questions: QuestionField[],
  answers: Record<string, unknown>,
  otherText: Record<string, string>,
): Record<string, unknown> {
  const merged: Record<string, unknown> = { ...answers };

  for (const field of questions) {
    const trimmed = (otherText[field.id] ?? "").trim();
    if (!trimmed) continue;

    if (field.otherFieldId) {
      merged[field.otherFieldId] = trimmed;
    } else if (field.inputType === "multi_select" && field.options.length > 0) {
      const existing = Array.isArray(merged[field.id]) ? [...(merged[field.id] as string[])] : [];
      if (!existing.includes(trimmed)) {
        existing.push(trimmed);
      }
      merged[field.id] = existing;
    } else {
      merged[field.id] = trimmed;
    }
  }

  return merged;
}

export function sanitizeToolDiffForCompute(diff: ToolDiff): ToolDiff {
  if (!diff.precomputed) return diff;

  const rawHash = diff.precomputed.contentHash as string | number;

  if (typeof rawHash === "string" && /^\d+$/.test(rawHash)) {
    return diff;
  }

  const safeHash =
    typeof rawHash === "number" && Number.isFinite(rawHash) && rawHash >= 0
      ? Math.min(Number.MAX_SAFE_INTEGER, Math.trunc(rawHash))
      : 0;

  return {
    ...diff,
    precomputed: {
      ...diff.precomputed,
      contentHash: String(safeHash),
    },
  };
}
