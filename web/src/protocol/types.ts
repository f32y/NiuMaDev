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
  ToolDiff,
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
