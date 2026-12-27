import type {
  ChatFeedBucket,
  ChatPhase,
  GroupedRow,
  QuestionField,
  RemoteChatSummary,
  RemoteDevicePlatform,
  RemoteFeedEntry,
  RemotePushType,
  RemoteRelayHint,
  ToolCallItem,
  WorkStep,
} from "./generated";

export * from "./generated";

export const OTHER_OPTION_SENTINEL = "__nmd_other__";

export const ALL_REMOTE_PUSH_KINDS: RemotePushType[] = [
  "turn_finished",
  "turn_failed",
  "approval_needed",
  "question_asked",
  "artifact_review_needed",
];

export type QuestionFieldInput =
  | { kind: "single_select"; selected: string | null; otherText: string }
  | { kind: "multi_select"; selected: string[]; useOther: boolean; otherText: string }
  | { kind: "boolean"; value: boolean | null }
  | { kind: "text"; value: string }
  | { kind: "number"; value: string }
  | { kind: "integer"; value: string };

export interface QuestionFormState {
  fields: Record<string, QuestionFieldInput>;
}

export type QuestionFieldError =
  | { code: "min_length"; min: number }
  | { code: "min_items"; min: number }
  | { code: "max_items"; max: number }
  | { code: "invalid_number" }
  | { code: "invalid_integer" };

export interface QuestionFieldValidationResult {
  valid: boolean;
  answered: boolean;
  error?: QuestionFieldError;
}

export interface QuestionFormValidation {
  allValid: boolean;
  answeredCount: number;
  firstInvalidIndex?: number;
  fields: Record<string, QuestionFieldValidationResult>;
}

export type RemoteFeedBucket = ChatFeedBucket;
export type WebGroupedRow = GroupedRow;
export type WorkStepEntry = WorkStep;

export type TransportType = "lan_wt" | "lan_ws" | "lan_wss" | "relay";

export type NetworkPreference = "auto" | "lan_only" | "relay_only";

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

const GENERIC_TOOL_TITLES = new Set([
  "tool call",
  "run_command",
  "run command",
  "exec_command",
  "shell_command",
  "execute",
  "bash",
  "shell",
  "pwsh",
  "exec",
  "read_file",
  "view_file",
  "open_file",
  "cat",
  "read",
  "edit_file",
  "write_file",
  "replace_file_content",
  "multi_replace_file_content",
  "apply_patch",
  "write_to_file",
  "edit",
  "write",
  "delete_file",
  "remove_file",
  "delete",
  "move_file",
  "rename_file",
  "move",
  "grep_search",
  "find_by_name",
  "search_web",
  "grep",
  "glob",
  "search",
  "read_url_content",
  "web_fetch",
  "fetch",
  "update_focus",
  "update_steps",
]);

function collapseWhitespace(raw: string): string {
  return raw.trim().replace(/\s+/g, " ");
}

function shortDisplayPath(raw: string): string {
  const normalized = raw.trim().replace(/\\/g, "/").replace(/\/+$/, "");
  if (!normalized) return "";
  const segments = normalized.split("/").filter(Boolean);
  if (segments.length === 0) return normalized;
  if (segments.length === 1) return segments[0];
  const parent = segments[segments.length - 2];
  const fileName = segments[segments.length - 1];
  return parent && parent !== "." ? `${parent}/${fileName}` : fileName;
}

export function resolveToolCallLabel(
  item: Pick<ToolCallItem, "name" | "title" | "locations" | "inputSummary">,
): string {
  const compactTitle = collapseWhitespace(item.title);
  if (compactTitle && !GENERIC_TOOL_TITLES.has(compactTitle.toLowerCase())) {
    return compactTitle;
  }

  const firstLocation = item.locations[0]?.path;
  if (firstLocation) {
    const shortPath = shortDisplayPath(firstLocation);
    if (shortPath) return shortPath;
  }

  const summary = item.inputSummary ? collapseWhitespace(item.inputSummary) : "";
  if (summary) {
    return summary;
  }

  if (compactTitle) {
    return compactTitle;
  }

  return collapseWhitespace(item.name);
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
    } else if (field.inputType === "single_select") {
      const selected = merged[field.id];
      if (!selected || selected === OTHER_OPTION_SENTINEL) {
        merged[field.id] = trimmed;
      }
    } else {
      merged[field.id] = trimmed;
    }
  }

  return merged;
}
