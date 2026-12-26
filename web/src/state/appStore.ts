import { create } from "zustand";
import { type Locale, detectDefaultLocale } from "../i18n";
import {
  type BackgroundTaskOutputSnapshot,
  type BlobRef,
  type ChatRenderPayload,
  type ConversationOutline,
  type FileReference,
  type NetworkPreference,
  type PairedHostRecord,
  type ProviderQuotaSnapshot,
  REMOTE_PROTOCOL_MAJOR,
  type RemoteAttachResult,
  type RemoteChatSummary,
  type RemoteEvent,
  type RemoteFeedEntry,
  type RemoteHostInfo,
  type RemoteProviderSummary,
  type RemoteWorkspaceSummary,
  type SubagentSummary,
  type ToolDiff,
  isRemoteVisibleChat,
  isRemoteVisibleFeedEntry,
} from "../protocol/types";
import {
  ALL_REMOTE_PUSH_KINDS,
  type RemotePushType,
  sealPushPayloadForTest,
  standardBase64ToBytes,
} from "../storage/pushCrypto";
import { deleteHostPushKey, getOrCreateHostPushKeyB64 } from "../storage/pushVault";
import {
  loadCachedChatSnapshot,
  loadCachedHostData,
  saveCachedChatSnapshot,
  saveCachedHostData,
} from "../storage/snapshotCache";
import { STORE_SNAPSHOTS, idbAllEntries, idbDelete } from "../storage/vault";
import {
  type LocalNetworkPermissionState,
  queryLocalNetworkPermission,
} from "../transport/happyEyeballs";
import { remoteManager } from "../transport/manager";
import { type HostConnectionState, logDiagnostic } from "../transport/types";
import {
  buildWebPushRelayEndpoint,
  ensureBrowserPushSubscriptionForRelay,
  getExistingPushSubscription,
  isWebPushSupported,
  resolveWebPushRelay,
  serializePushSubscription,
  unsubscribeBrowserPush,
} from "../transport/webPush";
import { WasmChatReplica, ensureWasmReady } from "../wasm/loader";
import * as wasmModule from "../wasm/loader";

export type ThemeMode = "system" | "light" | "dark";
export type MainTab = "feed" | "hosts" | "settings";

export interface HostCache {
  workspaces: RemoteWorkspaceSummary[];
  providers: RemoteProviderSummary[];
  providerQuotas: ProviderQuotaSnapshot[];
  chats: RemoteChatSummary[];
  feed: RemoteFeedEntry[];
}

export interface CrossHostFeedEntry extends RemoteFeedEntry {
  hostId: string;
  hostName: string;
}

export interface ActiveChatSelection {
  hostId: string;
  chatId: string;
}

export interface SubagentDrawerState {
  hostId: string;
  chatId: string;
  subagentId: string;
  summary: SubagentSummary | null;
  rowsJson: string | null;
  hasOlder: boolean;
  isLoading: boolean;
  error: string | null;
}

export interface BgTaskDrawerState {
  hostId: string;
  chatId: string;
  taskId: string;
  snapshot: BackgroundTaskOutputSnapshot | null;
  isLoading: boolean;
  error: string | null;
}

export interface HtmlPreviewState {
  hostId: string;
  renderId: string;
  title: string;
  html: string | null;
  isLoading: boolean;
  error: string | null;
}

export interface DiffModalState {
  title: string;
  diff: ToolDiff;
}

interface AppStoreState {
  initialized: boolean;
  deviceId: string;
  formattedDeviceId: string;
  guestMode: boolean;
  locale: Locale;
  theme: ThemeMode;
  globalNetworkPref: NetworkPreference;
  notificationsEnabled: boolean;
  webPushEnabled: boolean;
  webPushBusy: boolean;
  webPushKinds: RemotePushType[];
  lnaPermission: LocalNetworkPermissionState;
  pwaUpdatePending: boolean;

  activeTab: MainTab;
  pairingModalOpen: boolean;
  pendingPairUri: string | null;

  hosts: PairedHostRecord[];
  hostStates: Record<string, HostConnectionState>;
  hostData: Record<string, HostCache>;

  selectedChat: ActiveChatSelection | null;
  chatRender: ChatRenderPayload | null;
  chatLoading: boolean;
  chatError: string | null;

  diffModal: DiffModalState | null;
  htmlPreview: HtmlPreviewState | null;
  subagentDrawer: SubagentDrawerState | null;
  bgTaskDrawer: BgTaskDrawerState | null;
  outlineDrawer: ConversationOutline | null;
  toast: { tone: "info" | "error" | "success"; text: string } | null;

  bootstrap: () => Promise<void>;
  setActiveTab: (tab: MainTab) => void;
  setTheme: (theme: ThemeMode) => void;
  setLocale: (locale: Locale) => void;
  setGlobalNetworkPref: (pref: NetworkPreference) => void;
  setGuestMode: (enabled: boolean) => Promise<void>;
  setNotificationsEnabled: (enabled: boolean) => Promise<void>;
  enableWebPush: () => Promise<void>;
  disableWebPush: () => Promise<void>;
  sendTestWebPush: () => Promise<void>;
  toggleWebPushKind: (kind: RemotePushType) => Promise<void>;
  syncWebPushForHost: (hostId: string) => Promise<void>;
  setPwaUpdatePending: (pending: boolean) => void;
  refreshLnaPermission: () => Promise<void>;

  openPairingModal: (initialUri?: string | null) => void;
  closePairingModal: () => void;
  pairWithUri: (uri: string) => Promise<PairedHostRecord>;
  forgetHost: (hostId: string) => Promise<void>;
  renameHost: (hostId: string, name: string) => Promise<void>;
  updateHostEndpoints: (
    hostId: string,
    patch: {
      manualLanAddresses?: string[];
      lanWssUrls?: string[];
      networkPreference?: NetworkPreference | undefined;
    },
  ) => Promise<void>;
  retryHost: (hostId: string) => void;
  refreshHost: (hostId: string) => Promise<void>;

  selectChat: (hostId: string, chatId: string, isHibernated?: boolean) => Promise<void>;
  closeSelectedChat: () => void;
  loadOlderChatPage: () => Promise<void>;
  wakeHibernatedChat: () => Promise<boolean>;

  createChat: (
    hostId: string,
    workspaceId: string,
    providerId: string,
    title?: string,
  ) => Promise<void>;
  sendPrompt: (
    text: string,
    attachments: BlobRef[],
    references: FileReference[],
    intent: "auto" | "queue" | "steer",
  ) => Promise<void>;
  cancelTurn: () => Promise<void>;
  respondPermission: (
    hostId: string,
    chatId: string,
    requestId: string,
    optionId: string | null,
  ) => Promise<void>;
  respondQuestion: (
    hostId: string,
    chatId: string,
    requestId: string,
    answers: Record<string, unknown> | null,
  ) => Promise<void>;
  respondUrlElicitation: (
    hostId: string,
    chatId: string,
    requestId: string,
    action: "accept" | "decline" | "cancel",
  ) => Promise<void>;
  reviewArtifact: (
    hostId: string,
    chatId: string,
    artifactId: string,
    action: "approve" | "dismiss",
  ) => Promise<void>;
  setConfigOption: (configId: string, value: string) => Promise<void>;
  queueAction: (
    op:
      | "queue_steer"
      | "queue_remove"
      | "queue_update"
      | "queue_reorder"
      | "queue_pause"
      | "queue_resume"
      | "queue_clear",
    extra?: Record<string, unknown>,
  ) => Promise<void>;
  chatLifecycleAction: (
    op:
      | "chat_rename"
      | "chat_hibernate"
      | "chat_archive"
      | "chat_delete"
      | "chat_fork"
      | "chat_rewind",
    extra?: Record<string, unknown>,
  ) => Promise<void>;

  openDiffModal: (title: string, diff: ToolDiff) => void;
  closeDiffModal: () => void;
  openHtmlPreview: (hostId: string, renderId: string, title?: string) => Promise<void>;
  closeHtmlPreview: () => void;
  openSubagent: (hostId: string, chatId: string, subagentId: string) => Promise<void>;
  loadOlderSubagentPage: () => Promise<void>;
  stopSubagent: () => Promise<void>;
  closeSubagent: () => void;
  openBgTask: (hostId: string, chatId: string, taskId: string) => Promise<void>;
  stopBgTask: () => Promise<void>;
  closeBgTask: () => void;
  openOutline: () => Promise<void>;
  closeOutline: () => void;
  showToast: (tone: "info" | "error" | "success", text: string) => void;
  clearToast: () => void;
}

type StoreSet = (fn: (s: AppStoreState) => Partial<AppStoreState>) => void;
type StoreGet = () => AppStoreState;

const WEB_PAGE_SIZE = 80;
const HOST_READY_FALLBACK_DELAY_MS = 2_000;
const IDLE_HIDDEN_DETACH_MS = 5 * 60 * 1_000;

interface SyncRpcErrorDto {
  message: string;
  channelClosed?: boolean;
}

type SyncRpcResultDto<T> =
  | { status: "ok"; data: T }
  | { status: "err"; error: SyncRpcErrorDto };

type ChatSyncEffectDto =
  | { kind: "read_chat_cache"; epoch: number; hostId: string; chatId: string }
  | {
      kind: "write_chat_cache";
      hostId: string;
      chatId: string;
      snapshot: Record<string, unknown>;
      debounced: boolean;
    }
  | { kind: "send_rpc"; reqId: number; hostId: string; command: Record<string, unknown> }
  | { kind: "send_fire_and_forget"; hostId: string; command: Record<string, unknown> }
  | { kind: "emit_render_state"; immediate: boolean }
  | { kind: "retry_connection"; hostId: string }
  | { kind: "request_host_refresh"; hostId: string }
  | { kind: "notify_error"; message: string }
  | { kind: "prompt_submit_aborted"; message: string };

type SubagentSyncEffectDto =
  | { kind: "send_rpc"; reqId: number; hostId: string; command: Record<string, unknown> }
  | { kind: "send_fire_and_forget"; hostId: string; command: Record<string, unknown> }
  | { kind: "emit_render_state" }
  | { kind: "notify_error"; message: string };

type BgTaskSyncEffectDto =
  | { kind: "send_rpc"; reqId: number; hostId: string; command: Record<string, unknown> }
  | { kind: "send_fire_and_forget"; hostId: string; command: Record<string, unknown> }
  | { kind: "emit_render_state" };

type CatalogSyncEffectDto =
  | { kind: "read_host_cache"; hostId: string }
  | { kind: "write_host_cache"; hostId: string; snapshot: HostCache }
  | { kind: "evict_host_cache"; hostId: string }
  | { kind: "evict_chat_cache"; hostId: string; chatId: string }
  | { kind: "schedule_host_ready_fallback"; hostId: string; generation: number; delayMs: number }
  | { kind: "send_rpc"; reqId: number; hostId: string; command: Record<string, unknown> }
  | { kind: "retry_connection"; hostId: string }
  | {
      kind: "emit_catalog_changed";
      hostId: string | null;
      hostsChanged: boolean;
      hostDataChanged: boolean;
      feedChanged: boolean;
    };

type WasmChatReplicaExt = WasmChatReplica & {
  epoch?: () => number;
  rebindSubagent?: (from: string, to: string) => boolean;
  prependOlderPageCheckedJson?: (
    pageJson: string,
    requestEpoch: number,
    expectedBeforeSeq: number,
  ) => string;
};

type WasmChatReplicaCtorExt = typeof WasmChatReplica & {
  fromSubagentSnapshotJson?: (subagentId: string, json: string) => WasmChatReplica;
};

interface WasmChatSyncHandle {
  stepJson(inputJson: string): string;
  renderPayloadJson(): string;
  isHibernatedPreview(): boolean;
  isLoading(): boolean;
  hasOlderItems(): boolean;
  free(): void;
}

interface WasmSubagentSyncHandle {
  stepJson(inputJson: string): string;
  renderPayloadJson(): string;
  hasOlderItems(): boolean;
  free(): void;
}

interface WasmBgTaskSyncHandle {
  stepJson(inputJson: string): string;
  snapshotJson(): string;
  isLoading(): boolean;
  errorMessage(): string | undefined;
  free(): void;
}

interface WasmCatalogSyncHandle {
  stepJson(inputJson: string): string;
  hostDataJson(hostId: string): string | undefined;
  isChatHibernated(hostId: string, chatId: string): boolean;
  free(): void;
}

interface WasmSyncExports {
  WasmChatSyncEngine?: new (initialPageSize: number, olderPageSize: number) => WasmChatSyncHandle;
  WasmSubagentSyncEngine?: new (
    initialPageSize: number,
    olderPageSize: number,
  ) => WasmSubagentSyncHandle;
  WasmBackgroundTaskSyncEngine?: new () => WasmBgTaskSyncHandle;
  WasmHostCatalogSyncEngine?: new () => WasmCatalogSyncHandle;
}

function readOptionalWasmExport<K extends keyof WasmSyncExports>(key: K): WasmSyncExports[K] {
  try {
    return (wasmModule as unknown as WasmSyncExports)[key];
  } catch {
    return undefined;
  }
}

function connectionStateErrorMessage(state: HostConnectionState): string | null {
  switch (state.status) {
    case "offline":
      return "Host is currently offline.";
    case "refused":
      return "This device was revoked on the host. Forget and pair again.";
    case "version_mismatch":
      return `Host uses incompatible protocol v${state.hostMajor}.`;
    case "unreachable":
      return state.message;
    default:
      return null;
  }
}

function isTerminalOrOffline(state: HostConnectionState): boolean {
  return (
    state.status === "offline" ||
    state.status === "refused" ||
    state.status === "version_mismatch" ||
    state.status === "unreachable"
  );
}

function createSubagentReplica(subagentId: string, snapshotJson: string): WasmChatReplica {
  const ctor = WasmChatReplica as WasmChatReplicaCtorExt;
  if (typeof ctor.fromSubagentSnapshotJson === "function") {
    return ctor.fromSubagentSnapshotJson(subagentId, snapshotJson);
  }
  return WasmChatReplica.fromSnapshotJson(snapshotJson);
}

function replicaEpoch(replica: WasmChatReplica): number {
  const ext = replica as WasmChatReplicaExt;
  return typeof ext.epoch === "function" ? ext.epoch() : 0;
}

function rebindSubagentReplica(replica: WasmChatReplica, from: string, to: string): boolean {
  const ext = replica as WasmChatReplicaExt;
  return typeof ext.rebindSubagent === "function" ? ext.rebindSubagent(from, to) : false;
}

function prependOlderPageChecked(
  replica: WasmChatReplica,
  pageJson: string,
  requestEpoch: number,
  expectedBeforeSeq: number,
): "prepended" | "reached_start" | "rejected" {
  const ext = replica as WasmChatReplicaExt;
  if (typeof ext.prependOlderPageCheckedJson === "function") {
    const result = ext.prependOlderPageCheckedJson(pageJson, requestEpoch, expectedBeforeSeq);
    if (result === "prepended" || result === "reached_start") {
      return result;
    }
    return "rejected";
  }

  if (replica.startIndex() !== expectedBeforeSeq) {
    return "rejected";
  }
  const loaded = replica.prependOlderPageJson(pageJson);
  if (loaded) {
    return "prepended";
  }
  return replica.hasOlderItems() ? "rejected" : "reached_start";
}

function createEmptyHostCache(): HostCache {
  return { workspaces: [], providers: [], providerQuotas: [], chats: [], feed: [] };
}

/**
 * Fallback chat sync engine mirroring `nmd_remote_core::sync::chat::ChatSyncEngine`
 * when `web/src/wasm/` has not been rebuilt with `WasmChatSyncEngine`.
 */
class FallbackChatSyncEngine {
  private epoch = 0;
  private replicaGeneration = 0;
  private nextReqId = 1;
  private active: ActiveChatSelection | null = null;
  private connState: HostConnectionState = { status: "disconnected" };
  private cacheLoaded = false;
  private syncedFromHost = false;
  private markedRead = false;
  private replica: WasmChatReplica | null = null;
  private isHibernated = false;
  private loading = false;
  private errorMessage: string | null = null;
  private inFlightAttach: {
    reqId: number;
    kind: "live" | "cached_view";
    requestedSinceRevision?: number;
    replicaGenerationAtStart: number;
    replicaEpochAtStart: number | null;
  } | null = null;
  private inFlightPage: {
    reqId: number;
    requestEpoch: number;
    expectedBeforeSeq: number;
  } | null = null;
  private inFlightWake: number | null = null;
  private pendingPrompt: {
    text: string;
    attachments: BlobRef[];
    references: FileReference[];
    intent: "auto" | "queue" | "steer";
  } | null = null;

  private allocReqId(): number {
    return this.nextReqId++;
  }

  private currentRevision(): number | undefined {
    return this.replica ? this.replica.revision() : undefined;
  }

  private replaceReplica(snapshotJson: string): void {
    this.replica?.free();
    this.replica = WasmChatReplica.fromSnapshotJson(snapshotJson);
    this.replicaGeneration += 1;
    this.inFlightPage = null;
  }

  private emitDetachPrior(prior: ActiveChatSelection, effects: ChatSyncEffectDto[]): void {
    effects.push({
      kind: "send_fire_and_forget",
      hostId: prior.hostId,
      command: { op: "queue_set_editing", chatId: prior.chatId, itemId: null },
    });
    effects.push({
      kind: "send_fire_and_forget",
      hostId: prior.hostId,
      command: { op: "chat_detach", chatId: prior.chatId },
    });
  }

  private startLiveAttach(
    active: ActiveChatSelection,
    sinceRevision: number | undefined,
    effects: ChatSyncEffectDto[],
  ): void {
    const reqId = this.allocReqId();
    this.inFlightAttach = {
      reqId,
      kind: "live",
      requestedSinceRevision: sinceRevision,
      replicaGenerationAtStart: this.replicaGeneration,
      replicaEpochAtStart: this.replica ? replicaEpoch(this.replica) : null,
    };
    effects.push({
      kind: "send_rpc",
      reqId,
      hostId: active.hostId,
      command: {
        op: "chat_attach",
        chatId: active.chatId,
        sinceRevision,
        pageSize: WEB_PAGE_SIZE,
      },
    });
  }

  private startCachedViewFetch(active: ActiveChatSelection, effects: ChatSyncEffectDto[]): void {
    const reqId = this.allocReqId();
    this.inFlightAttach = {
      reqId,
      kind: "cached_view",
      replicaGenerationAtStart: this.replicaGeneration,
      replicaEpochAtStart: null,
    };
    effects.push({
      kind: "send_rpc",
      reqId,
      hostId: active.hostId,
      command: {
        op: "chat_get_cached_view",
        chatId: active.chatId,
        pageSize: WEB_PAGE_SIZE,
      },
    });
  }

  private emitMarkReadOnce(active: ActiveChatSelection, effects: ChatSyncEffectDto[]): void {
    if (this.markedRead) return;
    this.markedRead = true;
    effects.push({
      kind: "send_fire_and_forget",
      hostId: active.hostId,
      command: { op: "chat_mark_read", chatId: active.chatId },
    });
  }

  private flushPendingPrompt(active: ActiveChatSelection, effects: ChatSyncEffectDto[]): void {
    const prompt = this.pendingPrompt;
    if (!prompt) return;
    this.pendingPrompt = null;
    effects.push({
      kind: "send_rpc",
      reqId: this.allocReqId(),
      hostId: active.hostId,
      command: {
        op: "prompt_submit",
        chatId: active.chatId,
        text: prompt.text,
        attachments: prompt.attachments,
        references: prompt.references,
        intent: prompt.intent,
      },
    });
  }

  step(input: Record<string, unknown>): ChatSyncEffectDto[] {
    const effects: ChatSyncEffectDto[] = [];
    const kind = String(input.kind ?? "");

    switch (kind) {
      case "open": {
        const hostId = String(input.hostId);
        const chatId = String(input.chatId);
        const isHibernatedHint = Boolean(input.isHibernatedHint);
        const connState = input.connState as HostConnectionState;

        if (this.active && (this.active.hostId !== hostId || this.active.chatId !== chatId)) {
          this.emitDetachPrior(this.active, effects);
        }

        this.epoch += 1;
        this.replicaGeneration += 1;
        this.replica?.free();
        this.replica = null;
        this.active = { hostId, chatId };
        this.connState = connState;
        this.cacheLoaded = false;
        this.syncedFromHost = false;
        this.markedRead = false;
        this.isHibernated = isHibernatedHint;
        this.loading = true;
        this.errorMessage = null;
        this.inFlightAttach = null;
        this.inFlightPage = null;
        this.inFlightWake = null;
        this.pendingPrompt = null;

        effects.push({ kind: "read_chat_cache", epoch: this.epoch, hostId, chatId });
        effects.push({ kind: "emit_render_state", immediate: true });
        break;
      }

      case "cache_loaded": {
        const epoch = Number(input.epoch);
        const snapshot = input.snapshot as Record<string, unknown> | null;
        if (epoch !== this.epoch || this.cacheLoaded || !this.active) break;

        this.cacheLoaded = true;
        if (this.syncedFromHost || this.replica) break;

        let hydrated = false;
        if (snapshot && String(snapshot.sessionId ?? "") === this.active.chatId) {
          try {
            this.replaceReplica(JSON.stringify(snapshot));
            hydrated = true;
          } catch {
            this.replica = null;
          }
        }

        if (this.connState.status === "online") {
          if (hydrated) {
            effects.push({ kind: "emit_render_state", immediate: true });
          }
          if (this.isHibernated) {
            this.startCachedViewFetch(this.active, effects);
          } else {
            this.startLiveAttach(this.active, this.currentRevision(), effects);
            this.emitMarkReadOnce(this.active, effects);
          }
        } else if (isTerminalOrOffline(this.connState)) {
          this.loading = false;
          if (!this.replica) {
            this.errorMessage = connectionStateErrorMessage(this.connState);
          }
          effects.push({ kind: "emit_render_state", immediate: true });
        } else if (hydrated) {
          effects.push({ kind: "emit_render_state", immediate: true });
        }
        break;
      }

      case "connection_state_changed": {
        this.connState = input.state as HostConnectionState;
        if (!this.active || !this.cacheLoaded) break;

        if (this.connState.status === "online") {
          if (this.isHibernated) {
            if (!this.replica || !this.syncedFromHost) {
              if (!this.replica && (!this.loading || this.errorMessage !== null)) {
                this.loading = true;
                this.errorMessage = null;
                effects.push({ kind: "emit_render_state", immediate: true });
              }
              this.startCachedViewFetch(this.active, effects);
            }
          } else {
            if (!this.replica && (!this.loading || this.errorMessage !== null)) {
              this.loading = true;
              this.errorMessage = null;
              effects.push({ kind: "emit_render_state", immediate: true });
            }
            this.startLiveAttach(this.active, this.replica?.revision(), effects);
            this.emitMarkReadOnce(this.active, effects);
          }
        } else if (
          this.connState.status === "connecting" ||
          this.connState.status === "reconnecting"
        ) {
          if (!this.replica && (!this.loading || this.errorMessage !== null)) {
            this.loading = true;
            this.errorMessage = null;
            effects.push({ kind: "emit_render_state", immediate: true });
          }
        } else if (isTerminalOrOffline(this.connState)) {
          if (!this.replica) {
            this.loading = false;
            this.errorMessage = connectionStateErrorMessage(this.connState);
            effects.push({ kind: "emit_render_state", immediate: true });
          } else if (this.loading) {
            this.loading = false;
            effects.push({ kind: "emit_render_state", immediate: true });
          }
        }
        break;
      }

      case "incoming_event": {
        if (!this.active) break;
        const event = input.event as RemoteEvent;
        if (event.type === "chat_patch") {
          const patchChatId = String(event.patch.sessionId ?? "");
          if (patchChatId === this.active.chatId && this.replica) {
            const outcome = this.replica.applyPatchJson(JSON.stringify(event.patch));
            if (outcome === "applied") {
              effects.push({
                kind: "write_chat_cache",
                hostId: this.active.hostId,
                chatId: this.active.chatId,
                snapshot: JSON.parse(this.replica.snapshotJson()) as Record<string, unknown>,
                debounced: true,
              });
              effects.push({ kind: "emit_render_state", immediate: false });
            } else if (
              outcome === "gap" &&
              !this.inFlightAttach &&
              this.connState.status === "online"
            ) {
              this.startLiveAttach(this.active, undefined, effects);
            }
          }
        } else if (event.type === "chat_snapshot") {
          const snapChatId = String(event.snapshot.sessionId ?? "");
          if (snapChatId === this.active.chatId) {
            this.replaceReplica(JSON.stringify(event.snapshot));
            this.isHibernated = false;
            this.loading = false;
            this.errorMessage = null;
            this.syncedFromHost = true;
            effects.push({
              kind: "write_chat_cache",
              hostId: this.active.hostId,
              chatId: this.active.chatId,
              snapshot: JSON.parse(this.replica!.snapshotJson()) as Record<string, unknown>,
              debounced: false,
            });
            effects.push({ kind: "emit_render_state", immediate: true });
          }
        } else if (
          event.type === "chat_summary_changed" &&
          event.summary.chatId === this.active.chatId
        ) {
          if (event.summary.isHibernated && !this.isHibernated) {
            this.isHibernated = true;
            effects.push({ kind: "emit_render_state", immediate: true });
          } else if (!event.summary.isHibernated && this.isHibernated && this.inFlightWake === null) {
            this.isHibernated = false;
            effects.push({ kind: "emit_render_state", immediate: true });
            if (this.connState.status === "online" && !this.inFlightAttach) {
              this.startLiveAttach(this.active, this.replica?.revision(), effects);
            }
          }
        }
        break;
      }

      case "attach_response": {
        const reqId = Number(input.reqId);
        const result = input.result as SyncRpcResultDto<RemoteAttachResult>;
        if (!this.inFlightAttach || this.inFlightAttach.reqId !== reqId || this.inFlightAttach.kind !== "live") {
          break;
        }
        const pending = this.inFlightAttach;
        this.inFlightAttach = null;
        if (!this.active) break;

        if (result.status === "ok") {
          const res = result.data;
          if (res.mode === "snapshot") {
            this.replaceReplica(JSON.stringify(res.snapshot));
            this.isHibernated = false;
            this.loading = false;
            this.errorMessage = null;
            this.syncedFromHost = true;
            effects.push({
              kind: "write_chat_cache",
              hostId: this.active.hostId,
              chatId: this.active.chatId,
              snapshot: JSON.parse(this.replica!.snapshotJson()) as Record<string, unknown>,
              debounced: false,
            });
            effects.push({ kind: "emit_render_state", immediate: true });
            this.flushPendingPrompt(this.active, effects);
          } else if (res.mode === "catchup") {
            let needsFull = false;
            if (this.replica) {
              const sameReplica =
                this.replicaGeneration === pending.replicaGenerationAtStart &&
                pending.replicaEpochAtStart === replicaEpoch(this.replica);
              if (!sameReplica && this.replica.revision() !== res.currentRevision) {
                needsFull = true;
              } else {
                for (const patch of res.patches) {
                  if (this.replica.applyPatchJson(JSON.stringify(patch)) === "gap") {
                    needsFull = true;
                    break;
                  }
                }
                if (!needsFull && this.replica.revision() !== res.currentRevision) {
                  needsFull = true;
                }
              }
            } else {
              needsFull = true;
            }

            if (needsFull && pending.requestedSinceRevision !== undefined) {
              this.startLiveAttach(this.active, undefined, effects);
              break;
            }

            if (needsFull) {
              this.loading = false;
              this.errorMessage = "Failed to synchronize chat revision.";
              if (this.pendingPrompt) {
                this.pendingPrompt = null;
                effects.push({
                  kind: "prompt_submit_aborted",
                  message: this.errorMessage,
                });
              }
              effects.push({ kind: "emit_render_state", immediate: true });
              break;
            }

            this.isHibernated = false;
            this.loading = false;
            this.errorMessage = null;
            this.syncedFromHost = true;
            effects.push({
              kind: "write_chat_cache",
              hostId: this.active.hostId,
              chatId: this.active.chatId,
              snapshot: JSON.parse(this.replica!.snapshotJson()) as Record<string, unknown>,
              debounced: false,
            });
            effects.push({ kind: "emit_render_state", immediate: true });
            this.flushPendingPrompt(this.active, effects);
          }
        } else {
          if (this.pendingPrompt) {
            this.pendingPrompt = null;
            effects.push({ kind: "prompt_submit_aborted", message: result.error.message });
          }
          this.loading = false;
          this.errorMessage = result.error.message;
          effects.push({ kind: "emit_render_state", immediate: true });
        }
        break;
      }

      case "cached_view_response": {
        const reqId = Number(input.reqId);
        const result = input.result as SyncRpcResultDto<Record<string, unknown>>;
        if (
          !this.inFlightAttach ||
          this.inFlightAttach.reqId !== reqId ||
          this.inFlightAttach.kind !== "cached_view"
        ) {
          break;
        }
        this.inFlightAttach = null;
        if (!this.active) break;

        if (result.status === "ok") {
          this.replaceReplica(JSON.stringify(result.data));
          this.isHibernated = true;
          this.loading = false;
          this.errorMessage = null;
          this.syncedFromHost = true;
          effects.push({
            kind: "write_chat_cache",
            hostId: this.active.hostId,
            chatId: this.active.chatId,
            snapshot: JSON.parse(this.replica!.snapshotJson()) as Record<string, unknown>,
            debounced: false,
          });
          effects.push({ kind: "emit_render_state", immediate: true });
        } else {
          this.loading = false;
          this.errorMessage = result.error.message;
          effects.push({ kind: "emit_render_state", immediate: true });
        }
        break;
      }

      case "user_load_older": {
        if (!this.active || !this.replica || !this.replica.hasOlderItems() || this.inFlightPage) {
          break;
        }
        if (this.connState.status !== "online") break;

        const reqId = this.allocReqId();
        const requestEpoch = replicaEpoch(this.replica);
        const expectedBeforeSeq = this.replica.startIndex();
        this.inFlightPage = { reqId, requestEpoch, expectedBeforeSeq };
        effects.push({
          kind: "send_rpc",
          reqId,
          hostId: this.active.hostId,
          command: {
            op: "chat_load_page",
            chatId: this.active.chatId,
            beforeIndex: expectedBeforeSeq,
            pageSize: WEB_PAGE_SIZE,
          },
        });
        break;
      }

      case "load_page_response": {
        const reqId = Number(input.reqId);
        const result = input.result as SyncRpcResultDto<Record<string, unknown>>;
        if (!this.inFlightPage || this.inFlightPage.reqId !== reqId) break;
        const pending = this.inFlightPage;
        this.inFlightPage = null;
        if (!this.active) break;

        if (result.status === "ok") {
          if (!this.replica) break;
          const outcome = prependOlderPageChecked(
            this.replica,
            JSON.stringify(result.data),
            pending.requestEpoch,
            pending.expectedBeforeSeq,
          );
          if (outcome === "prepended" || outcome === "reached_start") {
            effects.push({
              kind: "write_chat_cache",
              hostId: this.active.hostId,
              chatId: this.active.chatId,
              snapshot: JSON.parse(this.replica.snapshotJson()) as Record<string, unknown>,
              debounced: false,
            });
            effects.push({ kind: "emit_render_state", immediate: true });
          }
        } else {
          effects.push({ kind: "notify_error", message: result.error.message });
        }
        break;
      }

      case "user_wake": {
        if (!this.active || this.inFlightWake !== null) break;
        if (this.connState.status !== "online") {
          this.loading = false;
          this.errorMessage = connectionStateErrorMessage(this.connState) ?? "Host is not connected.";
          effects.push({ kind: "emit_render_state", immediate: true });
          break;
        }
        this.loading = true;
        this.errorMessage = null;
        const reqId = this.allocReqId();
        this.inFlightWake = reqId;
        effects.push({ kind: "emit_render_state", immediate: true });
        effects.push({
          kind: "send_rpc",
          reqId,
          hostId: this.active.hostId,
          command: { op: "chat_load", chatId: this.active.chatId },
        });
        break;
      }

      case "wake_response": {
        const reqId = Number(input.reqId);
        const result = input.result as SyncRpcResultDto<null>;
        if (this.inFlightWake !== reqId) break;
        this.inFlightWake = null;
        if (!this.active) break;

        if (result.status === "ok") {
          this.isHibernated = false;
          this.startLiveAttach(this.active, undefined, effects);
          effects.push({ kind: "request_host_refresh", hostId: this.active.hostId });
        } else {
          this.loading = false;
          this.errorMessage = result.error.message;
          if (this.pendingPrompt) {
            this.pendingPrompt = null;
            effects.push({ kind: "prompt_submit_aborted", message: result.error.message });
          }
          effects.push({ kind: "emit_render_state", immediate: true });
        }
        break;
      }

      case "user_submit_prompt": {
        if (!this.active) break;
        if (this.connState.status !== "online") {
          effects.push({
            kind: "prompt_submit_aborted",
            message: connectionStateErrorMessage(this.connState) ?? "Host is not connected.",
          });
          break;
        }

        const prompt = {
          text: String(input.text ?? ""),
          attachments: (input.attachments as BlobRef[]) ?? [],
          references: (input.references as FileReference[]) ?? [],
          intent: (input.intent as "auto" | "queue" | "steer") ?? "auto",
        };

        if (this.isHibernated) {
          this.pendingPrompt = prompt;
          if (this.inFlightWake === null) {
            this.loading = true;
            this.errorMessage = null;
            const reqId = this.allocReqId();
            this.inFlightWake = reqId;
            effects.push({ kind: "emit_render_state", immediate: true });
            effects.push({
              kind: "send_rpc",
              reqId,
              hostId: this.active.hostId,
              command: { op: "chat_load", chatId: this.active.chatId },
            });
          }
          break;
        }

        effects.push({
          kind: "send_rpc",
          reqId: this.allocReqId(),
          hostId: this.active.hostId,
          command: {
            op: "prompt_submit",
            chatId: this.active.chatId,
            text: prompt.text,
            attachments: prompt.attachments,
            references: prompt.references,
            intent: prompt.intent,
          },
        });
        break;
      }

      case "idle_hidden_timeout": {
        if (!this.active || this.isHibernated || !this.replica) break;
        const payload = JSON.parse(
          this.replica.renderPayloadJson(false, false, undefined),
        ) as ChatRenderPayload;
        if (
          payload.slots.phase !== "prompting" &&
          payload.slots.phase !== "awaiting_permission"
        ) {
          effects.push({
            kind: "send_fire_and_forget",
            hostId: this.active.hostId,
            command: { op: "chat_detach", chatId: this.active.chatId },
          });
        }
        break;
      }

      case "visible_resumed": {
        if (
          this.active &&
          !this.isHibernated &&
          this.connState.status === "online" &&
          this.cacheLoaded &&
          !this.inFlightAttach
        ) {
          this.startLiveAttach(this.active, this.replica?.revision(), effects);
        }
        break;
      }

      case "close": {
        if (!this.active) break;
        const prior = this.active;
        this.active = null;
        this.epoch += 1;
        this.replicaGeneration += 1;
        this.cacheLoaded = false;
        this.syncedFromHost = false;
        this.markedRead = false;
        this.replica?.free();
        this.replica = null;
        this.isHibernated = false;
        this.loading = false;
        this.errorMessage = null;
        this.inFlightAttach = null;
        this.inFlightPage = null;
        this.inFlightWake = null;
        this.pendingPrompt = null;

        this.emitDetachPrior(prior, effects);
        effects.push({ kind: "emit_render_state", immediate: true });
        break;
      }

      default:
        break;
    }

    return effects;
  }

  renderPayload(): ChatRenderPayload | null {
    if (!this.active || !this.replica) return null;
    return JSON.parse(
      this.replica.renderPayloadJson(this.isHibernated, this.loading, this.errorMessage),
    ) as ChatRenderPayload;
  }

  isLoading(): boolean {
    return this.loading;
  }

  getErrorMessage(): string | null {
    return this.errorMessage;
  }

  hasActive(): boolean {
    return this.active !== null;
  }

  free(): void {
    this.replica?.free();
    this.replica = null;
  }
}

class ChatSyncAdapter {
  private wasm: WasmChatSyncHandle | null = null;
  private fallback: FallbackChatSyncEngine | null = null;

  private ensureEngine(): void {
    if (this.wasm || this.fallback) return;
    const ctor = readOptionalWasmExport("WasmChatSyncEngine");
    if (typeof ctor === "function") {
      try {
        this.wasm = new ctor(WEB_PAGE_SIZE, WEB_PAGE_SIZE);
        return;
      } catch {
        this.wasm = null;
      }
    }
    this.fallback = new FallbackChatSyncEngine();
  }

  step(input: Record<string, unknown>): ChatSyncEffectDto[] {
    this.ensureEngine();
    if (this.wasm) {
      return JSON.parse(this.wasm.stepJson(JSON.stringify(input))) as ChatSyncEffectDto[];
    }
    return this.fallback!.step(input);
  }

  readRenderState(): { render: ChatRenderPayload | null; loading: boolean; error: string | null } {
    this.ensureEngine();
    if (this.wasm) {
      const payload = JSON.parse(this.wasm.renderPayloadJson()) as ChatRenderPayload;
      const hasReplica = payload.revision > 0 || payload.rows.length > 0 || payload.totalItems > 0;
      return {
        render: payload.chatId && hasReplica ? payload : null,
        loading: payload.isLoading,
        error: payload.errorMessage ?? null,
      };
    }

    return {
      render: this.fallback!.renderPayload(),
      loading: this.fallback!.isLoading(),
      error: this.fallback!.getErrorMessage(),
    };
  }

  reset(): void {
    this.wasm?.free();
    this.wasm = null;
    this.fallback?.free();
    this.fallback = null;
  }
}

/**
 * Fallback subagent sync engine mirroring `nmd_remote_core::sync::streams::SubagentSyncEngine`.
 */
class FallbackSubagentSyncEngine {
  private nextReqId = 1;
  private active: { hostId: string; chatId: string; subagentId: string } | null = null;
  private connState: HostConnectionState = { status: "disconnected" };
  private summary: SubagentSummary | null = null;
  private replica: WasmChatReplica | null = null;
  private loading = false;
  private errorMessage: string | null = null;
  private inFlightAttach: number | null = null;
  private inFlightPage: {
    reqId: number;
    requestEpoch: number;
    expectedBeforeSeq: number;
  } | null = null;

  private startAttach(
    target: { hostId: string; chatId: string; subagentId: string },
    effects: SubagentSyncEffectDto[],
  ): void {
    const reqId = this.nextReqId++;
    this.inFlightAttach = reqId;
    effects.push({
      kind: "send_rpc",
      reqId,
      hostId: target.hostId,
      command: {
        op: "subagent_attach",
        chatId: target.chatId,
        subagentId: target.subagentId,
        pageSize: WEB_PAGE_SIZE,
      },
    });
  }

  step(input: Record<string, unknown>): SubagentSyncEffectDto[] {
    const effects: SubagentSyncEffectDto[] = [];
    const kind = String(input.kind ?? "");

    switch (kind) {
      case "open": {
        const hostId = String(input.hostId);
        const chatId = String(input.chatId);
        const subagentId = String(input.subagentId);
        const connState = input.connState as HostConnectionState;

        if (
          this.active &&
          (this.active.hostId !== hostId ||
            this.active.chatId !== chatId ||
            this.active.subagentId !== subagentId)
        ) {
          effects.push({
            kind: "send_fire_and_forget",
            hostId: this.active.hostId,
            command: {
              op: "subagent_detach",
              chatId: this.active.chatId,
              subagentId: this.active.subagentId,
            },
          });
        }

        this.active = { hostId, chatId, subagentId };
        this.connState = connState;
        this.summary = null;
        this.replica?.free();
        this.replica = null;
        this.loading = true;
        this.errorMessage = null;
        this.inFlightAttach = null;
        this.inFlightPage = null;

        if (connState.status === "online") {
          this.startAttach(this.active, effects);
        } else if (isTerminalOrOffline(connState)) {
          this.loading = false;
          this.errorMessage = connectionStateErrorMessage(connState);
        }
        effects.push({ kind: "emit_render_state" });
        break;
      }

      case "connection_state_changed": {
        this.connState = input.state as HostConnectionState;
        if (!this.active) break;

        if (this.connState.status === "online") {
          if (!this.replica && (!this.loading || this.errorMessage !== null)) {
            this.loading = true;
            this.errorMessage = null;
            effects.push({ kind: "emit_render_state" });
          }
          this.startAttach(this.active, effects);
        } else if (isTerminalOrOffline(this.connState) && !this.replica) {
          this.loading = false;
          this.errorMessage = connectionStateErrorMessage(this.connState);
          effects.push({ kind: "emit_render_state" });
        }
        break;
      }

      case "incoming_event": {
        if (!this.active) break;
        const event = input.event as RemoteEvent;
        if (
          event.type === "subagent_patch" &&
          event.chatId === this.active.chatId &&
          event.subagentId === this.active.subagentId &&
          this.replica
        ) {
          const outcome = this.replica.applyPatchJson(JSON.stringify(event.patch));
          if (outcome === "applied") {
            effects.push({ kind: "emit_render_state" });
          } else if (
            outcome === "gap" &&
            this.inFlightAttach === null &&
            this.connState.status === "online"
          ) {
            this.startAttach(this.active, effects);
          }
        } else if (
          event.type === "subagent_summary_updated" &&
          event.chatId === this.active.chatId &&
          event.summary.subagentId === this.active.subagentId
        ) {
          this.summary = event.summary;
          effects.push({ kind: "emit_render_state" });
        } else if (
          event.type === "subagent_rebound" &&
          event.chatId === this.active.chatId &&
          event.oldId === this.active.subagentId
        ) {
          this.active = { ...this.active, subagentId: event.newId };
          if (this.replica) {
            rebindSubagentReplica(this.replica, event.oldId, event.newId);
          }
          if (this.summary) {
            this.summary = { ...this.summary, subagentId: event.newId };
          }
          effects.push({ kind: "emit_render_state" });
        }
        break;
      }

      case "attach_response": {
        const reqId = Number(input.reqId);
        const result = input.result as SyncRpcResultDto<{
          subagentId: string;
          summary: SubagentSummary;
          view: Record<string, unknown>;
        }>;
        if (this.inFlightAttach !== reqId) break;
        this.inFlightAttach = null;
        if (!this.active) break;

        if (result.status === "ok") {
          const snap = result.data;
          this.active = { ...this.active, subagentId: snap.subagentId };
          this.summary = snap.summary;
          this.replica?.free();
          this.replica = createSubagentReplica(snap.subagentId, JSON.stringify(snap.view));
          this.loading = false;
          this.errorMessage = null;
          this.inFlightPage = null;
        } else {
          this.loading = false;
          if (!this.replica) {
            this.errorMessage = result.error.message;
          }
        }
        effects.push({ kind: "emit_render_state" });
        break;
      }

      case "user_load_older": {
        if (!this.active || !this.replica || !this.replica.hasOlderItems() || this.inFlightPage) {
          break;
        }
        if (this.connState.status !== "online") break;

        const reqId = this.nextReqId++;
        const requestEpoch = replicaEpoch(this.replica);
        const expectedBeforeSeq = this.replica.startIndex();
        this.inFlightPage = { reqId, requestEpoch, expectedBeforeSeq };
        effects.push({
          kind: "send_rpc",
          reqId,
          hostId: this.active.hostId,
          command: {
            op: "subagent_load_page",
            chatId: this.active.chatId,
            subagentId: this.active.subagentId,
            beforeIndex: expectedBeforeSeq,
            pageSize: WEB_PAGE_SIZE,
          },
        });
        break;
      }

      case "load_page_response": {
        const reqId = Number(input.reqId);
        const result = input.result as SyncRpcResultDto<Record<string, unknown>>;
        if (!this.inFlightPage || this.inFlightPage.reqId !== reqId) break;
        const pending = this.inFlightPage;
        this.inFlightPage = null;

        if (result.status === "ok" && this.replica) {
          const outcome = prependOlderPageChecked(
            this.replica,
            JSON.stringify(result.data),
            pending.requestEpoch,
            pending.expectedBeforeSeq,
          );
          if (outcome === "prepended" || outcome === "reached_start") {
            effects.push({ kind: "emit_render_state" });
          }
        } else if (result.status === "err") {
          effects.push({ kind: "notify_error", message: result.error.message });
        }
        break;
      }

      case "close": {
        if (!this.active) break;
        const prior = this.active;
        this.active = null;
        this.summary = null;
        this.replica?.free();
        this.replica = null;
        this.loading = false;
        this.errorMessage = null;
        this.inFlightAttach = null;
        this.inFlightPage = null;
        effects.push({
          kind: "send_fire_and_forget",
          hostId: prior.hostId,
          command: {
            op: "subagent_detach",
            chatId: prior.chatId,
            subagentId: prior.subagentId,
          },
        });
        effects.push({ kind: "emit_render_state" });
        break;
      }

      default:
        break;
    }

    return effects;
  }

  toDrawerState(): SubagentDrawerState | null {
    if (!this.active) return null;
    return {
      hostId: this.active.hostId,
      chatId: this.active.chatId,
      subagentId: this.active.subagentId,
      summary: this.summary,
      rowsJson: this.replica ? this.replica.renderSubagentRowsJson() : null,
      hasOlder: this.replica ? this.replica.hasOlderItems() : false,
      isLoading: this.loading,
      error: this.errorMessage,
    };
  }

  free(): void {
    this.replica?.free();
    this.replica = null;
  }
}

class SubagentSyncAdapter {
  private wasm: WasmSubagentSyncHandle | null = null;
  private fallback: FallbackSubagentSyncEngine | null = null;
  private activeHostId: string | null = null;
  private activeChatId: string | null = null;

  private ensureEngine(): void {
    if (this.wasm || this.fallback) return;
    const ctor = readOptionalWasmExport("WasmSubagentSyncEngine");
    if (typeof ctor === "function") {
      try {
        this.wasm = new ctor(WEB_PAGE_SIZE, WEB_PAGE_SIZE);
        return;
      } catch {
        this.wasm = null;
      }
    }
    this.fallback = new FallbackSubagentSyncEngine();
  }

  step(input: Record<string, unknown>): SubagentSyncEffectDto[] {
    this.ensureEngine();
    if (input.kind === "open") {
      this.activeHostId = String(input.hostId);
      this.activeChatId = String(input.chatId);
    } else if (input.kind === "close") {
      this.activeHostId = null;
      this.activeChatId = null;
    }

    if (this.wasm) {
      return JSON.parse(this.wasm.stepJson(JSON.stringify(input))) as SubagentSyncEffectDto[];
    }
    return this.fallback!.step(input);
  }

  toDrawerState(): SubagentDrawerState | null {
    this.ensureEngine();
    if (this.wasm) {
      if (!this.activeHostId || !this.activeChatId) return null;
      const raw = this.wasm.renderPayloadJson();
      const parsed = JSON.parse(raw) as {
        subagentId: string;
        summary: SubagentSummary | null;
        revision: number;
        totalItems: number;
        rows: unknown[];
        hasOlder: boolean;
        isLoading: boolean;
        errorMessage?: string | null;
      };
      const hasReplica = parsed.revision > 0 || parsed.rows.length > 0 || parsed.totalItems > 0;
      return {
        hostId: this.activeHostId,
        chatId: this.activeChatId,
        subagentId: parsed.subagentId,
        summary: parsed.summary ?? null,
        rowsJson: hasReplica ? raw : null,
        hasOlder: parsed.hasOlder,
        isLoading: parsed.isLoading,
        error: parsed.errorMessage ?? null,
      };
    }

    return this.fallback!.toDrawerState();
  }

  reset(): void {
    this.activeHostId = null;
    this.activeChatId = null;
    this.wasm?.free();
    this.wasm = null;
    this.fallback?.free();
    this.fallback = null;
  }
}

/**
 * Fallback background task sync engine mirroring `nmd_remote_core::sync::streams::BackgroundTaskSyncEngine`.
 */
class FallbackBgTaskSyncEngine {
  private nextReqId = 1;
  private active: { hostId: string; chatId: string; taskId: string } | null = null;
  private connState: HostConnectionState = { status: "disconnected" };
  private snapshot: BackgroundTaskOutputSnapshot | null = null;
  private loading = false;
  private errorMessage: string | null = null;
  private inFlightAttach: number | null = null;

  private startAttach(
    target: { hostId: string; chatId: string; taskId: string },
    effects: BgTaskSyncEffectDto[],
  ): void {
    const reqId = this.nextReqId++;
    this.inFlightAttach = reqId;
    effects.push({
      kind: "send_rpc",
      reqId,
      hostId: target.hostId,
      command: {
        op: "background_task_attach",
        chatId: target.chatId,
        taskId: target.taskId,
      },
    });
  }

  step(input: Record<string, unknown>): BgTaskSyncEffectDto[] {
    const effects: BgTaskSyncEffectDto[] = [];
    const kind = String(input.kind ?? "");

    switch (kind) {
      case "open": {
        const hostId = String(input.hostId);
        const chatId = String(input.chatId);
        const taskId = String(input.taskId);
        const connState = input.connState as HostConnectionState;

        if (
          this.active &&
          (this.active.hostId !== hostId ||
            this.active.chatId !== chatId ||
            this.active.taskId !== taskId)
        ) {
          effects.push({
            kind: "send_fire_and_forget",
            hostId: this.active.hostId,
            command: {
              op: "background_task_detach",
              chatId: this.active.chatId,
              taskId: this.active.taskId,
            },
          });
        }

        this.active = { hostId, chatId, taskId };
        this.connState = connState;
        this.snapshot = null;
        this.loading = true;
        this.errorMessage = null;
        this.inFlightAttach = null;

        if (connState.status === "online") {
          this.startAttach(this.active, effects);
        } else if (isTerminalOrOffline(connState)) {
          this.loading = false;
          this.errorMessage = connectionStateErrorMessage(connState);
        }
        effects.push({ kind: "emit_render_state" });
        break;
      }

      case "connection_state_changed": {
        this.connState = input.state as HostConnectionState;
        if (!this.active) break;

        if (this.connState.status === "online") {
          if (!this.snapshot && (!this.loading || this.errorMessage !== null)) {
            this.loading = true;
            this.errorMessage = null;
            effects.push({ kind: "emit_render_state" });
          }
          this.startAttach(this.active, effects);
        } else if (isTerminalOrOffline(this.connState) && !this.snapshot) {
          this.loading = false;
          this.errorMessage = connectionStateErrorMessage(this.connState);
          effects.push({ kind: "emit_render_state" });
        }
        break;
      }

      case "incoming_event": {
        if (!this.active) break;
        const event = input.event as RemoteEvent;
        if (
          event.type === "background_task_output" &&
          event.chatId === this.active.chatId &&
          event.delta.taskId === this.active.taskId &&
          this.snapshot
        ) {
          this.snapshot = {
            ...this.snapshot,
            summary: event.delta.summary ?? this.snapshot.summary,
            chunks: event.delta.replace
              ? event.delta.chunks
              : [...this.snapshot.chunks, ...event.delta.chunks],
            truncated: event.delta.truncated ?? this.snapshot.truncated,
            streaming: event.delta.streaming ?? this.snapshot.streaming,
          };
          effects.push({ kind: "emit_render_state" });
        }
        break;
      }

      case "attach_response": {
        const reqId = Number(input.reqId);
        const result = input.result as SyncRpcResultDto<BackgroundTaskOutputSnapshot>;
        if (this.inFlightAttach !== reqId) break;
        this.inFlightAttach = null;
        if (!this.active) break;

        if (result.status === "ok") {
          this.snapshot = result.data;
          this.loading = false;
          this.errorMessage = null;
        } else {
          this.loading = false;
          if (!this.snapshot) {
            this.errorMessage = result.error.message;
          }
        }
        effects.push({ kind: "emit_render_state" });
        break;
      }

      case "close": {
        if (!this.active) break;
        const prior = this.active;
        this.active = null;
        this.snapshot = null;
        this.loading = false;
        this.errorMessage = null;
        this.inFlightAttach = null;
        effects.push({
          kind: "send_fire_and_forget",
          hostId: prior.hostId,
          command: {
            op: "background_task_detach",
            chatId: prior.chatId,
            taskId: prior.taskId,
          },
        });
        effects.push({ kind: "emit_render_state" });
        break;
      }

      default:
        break;
    }

    return effects;
  }

  toDrawerState(): BgTaskDrawerState | null {
    if (!this.active) return null;
    return {
      hostId: this.active.hostId,
      chatId: this.active.chatId,
      taskId: this.active.taskId,
      snapshot: this.snapshot,
      isLoading: this.loading,
      error: this.errorMessage,
    };
  }
}

class BgTaskSyncAdapter {
  private wasm: WasmBgTaskSyncHandle | null = null;
  private fallback: FallbackBgTaskSyncEngine | null = null;
  private active: { hostId: string; chatId: string; taskId: string } | null = null;

  private ensureEngine(): void {
    if (this.wasm || this.fallback) return;
    const ctor = readOptionalWasmExport("WasmBackgroundTaskSyncEngine");
    if (typeof ctor === "function") {
      try {
        this.wasm = new ctor();
        return;
      } catch {
        this.wasm = null;
      }
    }
    this.fallback = new FallbackBgTaskSyncEngine();
  }

  step(input: Record<string, unknown>): BgTaskSyncEffectDto[] {
    this.ensureEngine();
    if (input.kind === "open") {
      this.active = {
        hostId: String(input.hostId),
        chatId: String(input.chatId),
        taskId: String(input.taskId),
      };
    } else if (input.kind === "close") {
      this.active = null;
    }

    if (this.wasm) {
      return JSON.parse(this.wasm.stepJson(JSON.stringify(input))) as BgTaskSyncEffectDto[];
    }
    return this.fallback!.step(input);
  }

  toDrawerState(): BgTaskDrawerState | null {
    this.ensureEngine();
    if (this.wasm) {
      if (!this.active) return null;
      const raw = this.wasm.snapshotJson();
      const parsed = raw !== "{}" ? (JSON.parse(raw) as BackgroundTaskOutputSnapshot) : null;
      return {
        hostId: this.active.hostId,
        chatId: this.active.chatId,
        taskId: this.active.taskId,
        snapshot: parsed,
        isLoading: this.wasm.isLoading(),
        error: this.wasm.errorMessage() ?? null,
      };
    }
    return this.fallback!.toDrawerState();
  }

  reset(): void {
    this.active = null;
    this.wasm?.free();
    this.wasm = null;
    this.fallback = null;
  }
}

interface CatalogHostEntry {
  cache: HostCache;
  connState: HostConnectionState;
  hasSynced: boolean;
  syncing: boolean;
  syncGeneration: number;
  latestInfoReqId: number | null;
  latestFeedReqId: number | null;
}

/**
 * Fallback multi-host catalog sync engine mirroring `nmd_remote_core::sync::catalog::HostCatalogSyncEngine`.
 */
class FallbackCatalogSyncEngine {
  private hosts = new Map<string, CatalogHostEntry>();
  private nextReqId = 1;

  private ensureEntry(hostId: string): CatalogHostEntry {
    let entry = this.hosts.get(hostId);
    if (!entry) {
      entry = {
        cache: createEmptyHostCache(),
        connState: { status: "disconnected" },
        hasSynced: false,
        syncing: false,
        syncGeneration: 0,
        latestInfoReqId: null,
        latestFeedReqId: null,
      };
      this.hosts.set(hostId, entry);
    }
    return entry;
  }

  private cloneCache(cache: HostCache): HostCache {
    return {
      workspaces: [...cache.workspaces],
      providers: [...cache.providers],
      providerQuotas: [...cache.providerQuotas],
      chats: [...cache.chats],
      feed: [...cache.feed],
    };
  }

  private emitHostInfoAndFeed(hostId: string, effects: CatalogSyncEffectDto[]): void {
    const entry = this.ensureEntry(hostId);
    const infoReqId = this.nextReqId++;
    const feedReqId = this.nextReqId++;
    entry.latestInfoReqId = infoReqId;
    entry.latestFeedReqId = feedReqId;
    effects.push({ kind: "send_rpc", reqId: infoReqId, hostId, command: { op: "host_info" } });
    effects.push({ kind: "send_rpc", reqId: feedReqId, hostId, command: { op: "feed_snapshot" } });
  }

  private emitFeed(hostId: string, effects: CatalogSyncEffectDto[]): void {
    const entry = this.ensureEntry(hostId);
    const feedReqId = this.nextReqId++;
    entry.latestFeedReqId = feedReqId;
    effects.push({ kind: "send_rpc", reqId: feedReqId, hostId, command: { op: "feed_snapshot" } });
  }

  private applyHostInfo(hostId: string, info: RemoteHostInfo): HostCache {
    const entry = this.ensureEntry(hostId);
    entry.cache = {
      workspaces: info.workspaces,
      providers: info.providers,
      providerQuotas: info.providerQuotas ?? [],
      chats: info.chats.filter(isRemoteVisibleChat),
      feed: entry.cache.feed,
    };
    entry.hasSynced = true;
    entry.syncing = false;
    entry.syncGeneration += 1;
    entry.latestInfoReqId = null;
    return this.cloneCache(entry.cache);
  }

  step(input: Record<string, unknown>): CatalogSyncEffectDto[] {
    const effects: CatalogSyncEffectDto[] = [];
    const kind = String(input.kind ?? "");
    const hostId = input.hostId ? String(input.hostId) : "";

    switch (kind) {
      case "register_host": {
        this.ensureEntry(hostId);
        effects.push({ kind: "read_host_cache", hostId });
        break;
      }

      case "cache_loaded": {
        const entry = this.hosts.get(hostId);
        const cached = input.cached as HostCache | null;
        if (!entry || entry.hasSynced || !cached) break;

        entry.cache = {
          workspaces: cached.workspaces,
          providers: cached.providers,
          providerQuotas: cached.providerQuotas ?? [],
          chats: cached.chats.filter(isRemoteVisibleChat),
          feed: cached.feed.filter(isRemoteVisibleFeedEntry),
        };
        effects.push({
          kind: "emit_catalog_changed",
          hostId,
          hostsChanged: false,
          hostDataChanged: true,
          feedChanged: true,
        });
        break;
      }

      case "connection_state_changed": {
        const entry = this.ensureEntry(hostId);
        const state = input.state as HostConnectionState;
        entry.connState = state;
        entry.syncGeneration += 1;

        if (state.status === "online") {
          entry.syncing = true;
          effects.push({
            kind: "emit_catalog_changed",
            hostId,
            hostsChanged: true,
            hostDataChanged: false,
            feedChanged: false,
          });
          effects.push({
            kind: "schedule_host_ready_fallback",
            hostId,
            generation: entry.syncGeneration,
            delayMs: HOST_READY_FALLBACK_DELAY_MS,
          });
        } else {
          entry.syncing = false;
          effects.push({
            kind: "emit_catalog_changed",
            hostId,
            hostsChanged: true,
            hostDataChanged: false,
            feedChanged: false,
          });
        }
        break;
      }

      case "host_ready_fallback_timer_fired": {
        const generation = Number(input.generation);
        const entry = this.hosts.get(hostId);
        if (
          entry &&
          entry.connState.status === "online" &&
          entry.syncing &&
          entry.syncGeneration === generation
        ) {
          this.emitHostInfoAndFeed(hostId, effects);
        }
        break;
      }

      case "incoming_event": {
        const event = input.event as RemoteEvent;
        switch (event.type) {
          case "host_ready": {
            const snapshot = this.applyHostInfo(hostId, event.info);
            effects.push({ kind: "write_host_cache", hostId, snapshot });
            effects.push({
              kind: "emit_catalog_changed",
              hostId,
              hostsChanged: true,
              hostDataChanged: true,
              feedChanged: false,
            });
            this.emitFeed(hostId, effects);
            break;
          }
          case "workspaces_changed": {
            const entry = this.ensureEntry(hostId);
            entry.cache = { ...entry.cache, workspaces: event.workspaces };
            effects.push({
              kind: "write_host_cache",
              hostId,
              snapshot: this.cloneCache(entry.cache),
            });
            effects.push({
              kind: "emit_catalog_changed",
              hostId,
              hostsChanged: false,
              hostDataChanged: true,
              feedChanged: false,
            });
            break;
          }
          case "providers_changed": {
            const entry = this.ensureEntry(hostId);
            entry.cache = { ...entry.cache, providers: event.providers };
            effects.push({
              kind: "write_host_cache",
              hostId,
              snapshot: this.cloneCache(entry.cache),
            });
            effects.push({
              kind: "emit_catalog_changed",
              hostId,
              hostsChanged: false,
              hostDataChanged: true,
              feedChanged: false,
            });
            break;
          }
          case "provider_quotas": {
            const entry = this.ensureEntry(hostId);
            entry.cache = { ...entry.cache, providerQuotas: event.quotas };
            effects.push({
              kind: "write_host_cache",
              hostId,
              snapshot: this.cloneCache(entry.cache),
            });
            effects.push({
              kind: "emit_catalog_changed",
              hostId,
              hostsChanged: false,
              hostDataChanged: true,
              feedChanged: false,
            });
            break;
          }
          case "chat_summary_changed": {
            const entry = this.ensureEntry(hostId);
            let dataChanged = false;
            let feedChanged = false;
            if (!isRemoteVisibleChat(event.summary)) {
              const nextChats = entry.cache.chats.filter((c) => c.chatId !== event.summary.chatId);
              const nextFeed = entry.cache.feed.filter(
                (f) => f.chat.chatId !== event.summary.chatId,
              );
              dataChanged = nextChats.length !== entry.cache.chats.length;
              feedChanged = nextFeed.length !== entry.cache.feed.length;
              entry.cache = { ...entry.cache, chats: nextChats, feed: nextFeed };
            } else {
              const exists = entry.cache.chats.some((c) => c.chatId === event.summary.chatId);
              const nextChats = exists
                ? entry.cache.chats.map((c) =>
                    c.chatId === event.summary.chatId ? event.summary : c,
                  )
                : [event.summary, ...entry.cache.chats];
              entry.cache = { ...entry.cache, chats: nextChats };
              dataChanged = true;
            }

            if (dataChanged || feedChanged) {
              effects.push({
                kind: "write_host_cache",
                hostId,
                snapshot: this.cloneCache(entry.cache),
              });
              effects.push({
                kind: "emit_catalog_changed",
                hostId,
                hostsChanged: false,
                hostDataChanged: dataChanged,
                feedChanged,
              });
            }

            if (event.summary.chatType !== "side" && entry.connState.status === "online") {
              this.emitFeed(hostId, effects);
            }
            break;
          }
          case "chat_deleted": {
            const entry = this.hosts.get(hostId);
            effects.push({ kind: "evict_chat_cache", hostId, chatId: event.chatId });
            if (entry) {
              entry.cache = {
                ...entry.cache,
                chats: entry.cache.chats.filter((c) => c.chatId !== event.chatId),
                feed: entry.cache.feed.filter((f) => f.chat.chatId !== event.chatId),
              };
              effects.push({
                kind: "write_host_cache",
                hostId,
                snapshot: this.cloneCache(entry.cache),
              });
              effects.push({
                kind: "emit_catalog_changed",
                hostId,
                hostsChanged: false,
                hostDataChanged: true,
                feedChanged: true,
              });
            }
            break;
          }
          default:
            break;
        }
        break;
      }

      case "host_info_response": {
        const reqId = Number(input.reqId);
        const result = input.result as SyncRpcResultDto<RemoteHostInfo>;
        const entry = this.hosts.get(hostId);
        if (!entry || entry.latestInfoReqId !== reqId) break;

        if (result.status === "ok") {
          const snapshot = this.applyHostInfo(hostId, result.data);
          effects.push({ kind: "write_host_cache", hostId, snapshot });
          effects.push({
            kind: "emit_catalog_changed",
            hostId,
            hostsChanged: true,
            hostDataChanged: true,
            feedChanged: false,
          });
        } else {
          const wasSyncing = entry.syncing;
          entry.syncing = false;
          entry.latestInfoReqId = null;
          if (wasSyncing) {
            effects.push({
              kind: "emit_catalog_changed",
              hostId,
              hostsChanged: true,
              hostDataChanged: false,
              feedChanged: false,
            });
          }
        }
        break;
      }

      case "feed_snapshot_response": {
        const reqId = Number(input.reqId);
        const result = input.result as SyncRpcResultDto<RemoteFeedEntry[]>;
        const entry = this.hosts.get(hostId);
        if (!entry || entry.latestFeedReqId !== reqId) break;
        entry.latestFeedReqId = null;

        if (result.status === "ok" && Array.isArray(result.data)) {
          entry.cache = {
            ...entry.cache,
            feed: result.data.filter(isRemoteVisibleFeedEntry),
          };
          effects.push({
            kind: "write_host_cache",
            hostId,
            snapshot: this.cloneCache(entry.cache),
          });
          effects.push({
            kind: "emit_catalog_changed",
            hostId,
            hostsChanged: false,
            hostDataChanged: false,
            feedChanged: true,
          });
        }
        break;
      }

      case "user_refresh_host": {
        const entry = this.ensureEntry(hostId);
        if (entry.connState.status === "online") {
          entry.syncing = true;
          entry.syncGeneration += 1;
          effects.push({
            kind: "emit_catalog_changed",
            hostId,
            hostsChanged: true,
            hostDataChanged: false,
            feedChanged: false,
          });
          this.emitHostInfoAndFeed(hostId, effects);
        } else {
          effects.push({ kind: "retry_connection", hostId });
        }
        break;
      }

      case "user_refresh_feed": {
        const entry = this.hosts.get(hostId);
        if (entry && entry.connState.status === "online") {
          this.emitFeed(hostId, effects);
        }
        break;
      }

      case "delete_chat_local": {
        const chatId = String(input.chatId);
        const entry = this.hosts.get(hostId);
        effects.push({ kind: "evict_chat_cache", hostId, chatId });
        if (entry) {
          entry.cache = {
            ...entry.cache,
            chats: entry.cache.chats.filter((c) => c.chatId !== chatId),
            feed: entry.cache.feed.filter((f) => f.chat.chatId !== chatId),
          };
          effects.push({
            kind: "write_host_cache",
            hostId,
            snapshot: this.cloneCache(entry.cache),
          });
          effects.push({
            kind: "emit_catalog_changed",
            hostId,
            hostsChanged: false,
            hostDataChanged: true,
            feedChanged: true,
          });
        }
        break;
      }

      case "forget_host": {
        this.hosts.delete(hostId);
        effects.push({ kind: "evict_host_cache", hostId });
        effects.push({
          kind: "emit_catalog_changed",
          hostId,
          hostsChanged: true,
          hostDataChanged: true,
          feedChanged: true,
        });
        break;
      }

      default:
        break;
    }

    return effects;
  }

  hostData(hostId: string): HostCache | null {
    const entry = this.hosts.get(hostId);
    return entry ? this.cloneCache(entry.cache) : null;
  }

  isChatHibernated(hostId: string, chatId: string): boolean {
    const entry = this.hosts.get(hostId);
    return entry?.cache.chats.find((c) => c.chatId === chatId)?.isHibernated ?? false;
  }
}

class CatalogSyncAdapter {
  private wasm: WasmCatalogSyncHandle | null = null;
  private fallback: FallbackCatalogSyncEngine | null = null;

  private ensureEngine(): void {
    if (this.wasm || this.fallback) return;
    const ctor = readOptionalWasmExport("WasmHostCatalogSyncEngine");
    if (typeof ctor === "function") {
      try {
        this.wasm = new ctor();
        return;
      } catch {
        this.wasm = null;
      }
    }
    this.fallback = new FallbackCatalogSyncEngine();
  }

  step(input: Record<string, unknown>): CatalogSyncEffectDto[] {
    this.ensureEngine();
    if (this.wasm) {
      return JSON.parse(this.wasm.stepJson(JSON.stringify(input))) as CatalogSyncEffectDto[];
    }
    return this.fallback!.step(input);
  }

  hostData(hostId: string): HostCache | null {
    this.ensureEngine();
    if (this.wasm) {
      const raw = this.wasm.hostDataJson(hostId);
      if (!raw) return null;
      const parsed = JSON.parse(raw) as Partial<HostCache>;
      return {
        workspaces: parsed.workspaces ?? [],
        providers: parsed.providers ?? [],
        providerQuotas: parsed.providerQuotas ?? [],
        chats: parsed.chats ?? [],
        feed: parsed.feed ?? [],
      };
    }
    return this.fallback!.hostData(hostId);
  }

  isChatHibernated(hostId: string, chatId: string): boolean {
    this.ensureEngine();
    if (this.wasm) {
      return this.wasm.isChatHibernated(hostId, chatId);
    }
    return this.fallback!.isChatHibernated(hostId, chatId);
  }

  reset(): void {
    this.wasm?.free();
    this.wasm = null;
    this.fallback = null;
  }
}

const chatSync = new ChatSyncAdapter();
const subagentSync = new SubagentSyncAdapter();
const bgTaskSync = new BgTaskSyncAdapter();
const catalogSync = new CatalogSyncAdapter();

let activeChatRaf: number | null = null;
let bgIdleDetachTimer: ReturnType<typeof setTimeout> | null = null;
const hostFallbackTimers = new Map<string, ReturnType<typeof setTimeout>>();
let swMessageBound = false;
const notifiedNeedsYouIds = new Set<string>();

function readStorageItem(key: string): string | null {
  try {
    return typeof localStorage !== "undefined" ? localStorage.getItem(key) : null;
  } catch {
    return null;
  }
}

function cancelActiveChatRaf(): void {
  if (activeChatRaf !== null) {
    if (typeof cancelAnimationFrame === "function") {
      cancelAnimationFrame(activeChatRaf);
    }
    activeChatRaf = null;
  }
}

function clearHostFallbackTimer(hostId: string): void {
  const timer = hostFallbackTimers.get(hostId);
  if (timer !== undefined) {
    clearTimeout(timer);
    hostFallbackTimers.delete(hostId);
  }
}

function clearAllHostFallbackTimers(): void {
  for (const timer of hostFallbackTimers.values()) {
    clearTimeout(timer);
  }
  hostFallbackTimers.clear();
}

function getHostConnState(hostId: string, state: AppStoreState): HostConnectionState {
  const client = remoteManager.getClient(hostId);
  if (client) return client.getState();
  return state.hostStates[hostId] ?? { status: "offline" };
}

async function evictCachedChatSnapshot(hostId: string, chatId: string): Promise<void> {
  try {
    await idbDelete(STORE_SNAPSHOTS, `chat:${hostId}:${chatId}`);
  } catch {
    // Ignore eviction errors when IndexedDB is unavailable.
  }
}

async function evictCachedHostSnapshots(hostId: string): Promise<void> {
  try {
    await idbDelete(STORE_SNAPSHOTS, `host:${hostId}`);
    const entries = await idbAllEntries<unknown>(STORE_SNAPSHOTS);
    const prefix = `chat:${hostId}:`;
    for (const entry of entries) {
      if (entry.key.startsWith(prefix)) {
        await idbDelete(STORE_SNAPSHOTS, entry.key);
      }
    }
  } catch {
    // Ignore eviction errors when IndexedDB is unavailable.
  }
}

function buildPersistableHostInfo(
  hostId: string,
  cache: HostCache,
  state: AppStoreState,
): RemoteHostInfo {
  const rec = state.hosts.find((h) => h.hostId === hostId);
  return {
    hostId,
    hostName: rec?.hostName ?? hostId,
    platform: rec?.platform ?? "other",
    appVersion: rec?.appVersion ?? "",
    protocolVersion: REMOTE_PROTOCOL_MAJOR,
    lanAddresses: rec?.lanAddresses ?? [],
    workspaces: cache.workspaces,
    providers: cache.providers,
    providerQuotas: cache.providerQuotas,
    chats: cache.chats,
  };
}

function flushChatRenderState(set: StoreSet, immediate: boolean): void {
  if (immediate) {
    cancelActiveChatRaf();
    const snap = chatSync.readRenderState();
    set(() => ({ chatRender: snap.render, chatLoading: snap.loading, chatError: snap.error }));
    return;
  }

  if (activeChatRaf !== null) return;

  activeChatRaf = requestAnimationFrame(() => {
    activeChatRaf = null;
    const snap = chatSync.readRenderState();
    set(() => ({ chatRender: snap.render, chatLoading: snap.loading, chatError: snap.error }));
  });
}

async function executeChatEffects(
  effects: ChatSyncEffectDto[],
  set: StoreSet,
  get: StoreGet,
  throwOnPromptAbort = false,
): Promise<void> {
  const pending: Promise<void>[] = [];

  for (const eff of effects) {
    switch (eff.kind) {
      case "read_chat_cache": {
        pending.push(
          (async () => {
            await ensureWasmReady();
            const cached = await loadCachedChatSnapshot(eff.hostId, eff.chatId);
            let snapshotObj: Record<string, unknown> | null = null;
            if (cached?.snapshotJson) {
              try {
                snapshotObj = JSON.parse(cached.snapshotJson) as Record<string, unknown>;
              } catch {
                snapshotObj = null;
              }
            }
            const next = chatSync.step({
              kind: "cache_loaded",
              epoch: eff.epoch,
              snapshot: snapshotObj,
            });
            await executeChatEffects(next, set, get, throwOnPromptAbort);
          })(),
        );
        break;
      }

      case "write_chat_cache": {
        const snapJson = JSON.stringify(eff.snapshot);
        const cursor = eff.snapshot.cursor as { revision?: number } | undefined;
        const revision = Number(cursor?.revision ?? 0);
        void saveCachedChatSnapshot(eff.hostId, eff.chatId, snapJson, revision);
        break;
      }

      case "send_fire_and_forget": {
        const client = remoteManager.getClient(eff.hostId);
        void client?.request(eff.command).catch(() => undefined);
        break;
      }

      case "emit_render_state": {
        flushChatRenderState(set, eff.immediate);
        break;
      }

      case "retry_connection": {
        remoteManager.retryHost(eff.hostId);
        break;
      }

      case "request_host_refresh": {
        void get().refreshHost(eff.hostId);
        break;
      }

      case "notify_error": {
        get().showToast("error", eff.message);
        break;
      }

      case "prompt_submit_aborted": {
        if (throwOnPromptAbort) {
          throw new Error(eff.message);
        }
        break;
      }

      case "send_rpc": {
        const op = String(eff.command.op ?? "");
        const client = remoteManager.getClient(eff.hostId);

        if (op === "prompt_submit") {
          pending.push(
            (async () => {
              if (!client) throw new Error("Host is offline");
              await client.request(eff.command);
            })(),
          );
          break;
        }

        const runRpc = async (): Promise<void> => {
          let result: SyncRpcResultDto<unknown>;
          try {
            if (!client) throw new Error("Host is offline");
            const data = await client.request(eff.command);
            await ensureWasmReady();
            result = { status: "ok", data };
          } catch (err) {
            result = {
              status: "err",
              error: {
                message: err instanceof Error ? err.message : String(err),
                channelClosed: false,
              },
            };
          }

          const responseKind =
            op === "chat_attach"
              ? "attach_response"
              : op === "chat_get_cached_view"
                ? "cached_view_response"
                : op === "chat_load_page"
                  ? "load_page_response"
                  : op === "chat_load"
                    ? "wake_response"
                    : null;

          if (!responseKind) return;

          const payload =
            responseKind === "wake_response" && result.status === "ok"
              ? { status: "ok", data: null }
              : result;

          const next = chatSync.step({
            kind: responseKind,
            reqId: eff.reqId,
            result: payload,
          });
          await executeChatEffects(next, set, get, throwOnPromptAbort);
        };

        pending.push(runRpc());
        break;
      }
    }
  }

  if (pending.length > 0) {
    await Promise.all(pending);
  }
}

async function executeSubagentEffects(
  effects: SubagentSyncEffectDto[],
  set: StoreSet,
  get: StoreGet,
): Promise<void> {
  const pending: Promise<void>[] = [];

  for (const eff of effects) {
    switch (eff.kind) {
      case "send_fire_and_forget": {
        const client = remoteManager.getClient(eff.hostId);
        void client?.request(eff.command).catch(() => undefined);
        break;
      }
      case "emit_render_state": {
        set(() => ({ subagentDrawer: subagentSync.toDrawerState() }));
        break;
      }
      case "notify_error": {
        get().showToast("error", eff.message);
        break;
      }
      case "send_rpc": {
        const op = String(eff.command.op ?? "");
        const client = remoteManager.getClient(eff.hostId);

        pending.push(
          (async () => {
            let result: SyncRpcResultDto<unknown>;
            try {
              if (!client) throw new Error("Host offline");
              const data = await client.request(eff.command);
              await ensureWasmReady();
              result = { status: "ok", data };
            } catch (err) {
              result = {
                status: "err",
                error: {
                  message: err instanceof Error ? err.message : String(err),
                  channelClosed: false,
                },
              };
            }

            const responseKind =
              op === "subagent_attach"
                ? "attach_response"
                : op === "subagent_load_page"
                  ? "load_page_response"
                  : null;
            if (!responseKind) return;

            const next = subagentSync.step({
              kind: responseKind,
              reqId: eff.reqId,
              result,
            });
            await executeSubagentEffects(next, set, get);
          })(),
        );
        break;
      }
    }
  }

  if (pending.length > 0) {
    await Promise.all(pending);
  }
}

async function executeBgTaskEffects(
  effects: BgTaskSyncEffectDto[],
  set: StoreSet,
): Promise<void> {
  const pending: Promise<void>[] = [];

  for (const eff of effects) {
    switch (eff.kind) {
      case "send_fire_and_forget": {
        const client = remoteManager.getClient(eff.hostId);
        void client?.request(eff.command).catch(() => undefined);
        break;
      }
      case "emit_render_state": {
        set(() => ({ bgTaskDrawer: bgTaskSync.toDrawerState() }));
        break;
      }
      case "send_rpc": {
        const client = remoteManager.getClient(eff.hostId);
        pending.push(
          (async () => {
            let result: SyncRpcResultDto<unknown>;
            try {
              if (!client) throw new Error("Host offline");
              const data = await client.request(eff.command);
              result = { status: "ok", data };
            } catch (err) {
              result = {
                status: "err",
                error: {
                  message: err instanceof Error ? err.message : String(err),
                  channelClosed: false,
                },
              };
            }

            const next = bgTaskSync.step({
              kind: "attach_response",
              reqId: eff.reqId,
              result,
            });
            await executeBgTaskEffects(next, set);
          })(),
        );
        break;
      }
    }
  }

  if (pending.length > 0) {
    await Promise.all(pending);
  }
}

async function executeCatalogEffects(
  effects: CatalogSyncEffectDto[],
  set: StoreSet,
  get: StoreGet,
): Promise<void> {
  const pending: Promise<void>[] = [];

  for (const eff of effects) {
    switch (eff.kind) {
      case "read_host_cache": {
        pending.push(
          (async () => {
            const cached = await loadCachedHostData(eff.hostId);
            const mapped: HostCache | null = cached
              ? {
                  workspaces: cached.info.workspaces,
                  providers: cached.info.providers,
                  providerQuotas: cached.info.providerQuotas ?? [],
                  chats: cached.info.chats.filter(isRemoteVisibleChat),
                  feed: cached.feed.filter(isRemoteVisibleFeedEntry),
                }
              : null;

            const next = catalogSync.step({
              kind: "cache_loaded",
              hostId: eff.hostId,
              cached: mapped,
            });
            await executeCatalogEffects(next, set, get);
          })(),
        );
        break;
      }

      case "write_host_cache": {
        const info = buildPersistableHostInfo(eff.hostId, eff.snapshot, get());
        void saveCachedHostData(eff.hostId, info, eff.snapshot.feed);
        break;
      }

      case "evict_host_cache": {
        clearHostFallbackTimer(eff.hostId);
        pending.push(evictCachedHostSnapshots(eff.hostId));
        break;
      }

      case "evict_chat_cache": {
        pending.push(evictCachedChatSnapshot(eff.hostId, eff.chatId));
        break;
      }

      case "schedule_host_ready_fallback": {
        clearHostFallbackTimer(eff.hostId);
        const timer = setTimeout(() => {
          hostFallbackTimers.delete(eff.hostId);
          const next = catalogSync.step({
            kind: "host_ready_fallback_timer_fired",
            hostId: eff.hostId,
            generation: eff.generation,
          });
          void executeCatalogEffects(next, set, get);
        }, eff.delayMs);
        hostFallbackTimers.set(eff.hostId, timer);
        break;
      }

      case "retry_connection": {
        remoteManager.retryHost(eff.hostId);
        break;
      }

      case "emit_catalog_changed": {
        if (eff.hostId && (eff.hostDataChanged || eff.feedChanged)) {
          const updated = catalogSync.hostData(eff.hostId);
          set((s) => {
            const nextData = { ...s.hostData };
            if (updated) {
              nextData[eff.hostId!] = updated;
            } else {
              delete nextData[eff.hostId!];
            }
            return { hostData: nextData };
          });
        }
        if (eff.feedChanged) {
          updateDocumentBadgeAndNotify(get());
        }
        break;
      }

      case "send_rpc": {
        const op = String(eff.command.op ?? "");
        const client = remoteManager.getClient(eff.hostId);

        pending.push(
          (async () => {
            let result: SyncRpcResultDto<unknown>;
            try {
              if (!client || client.getState().status !== "online") {
                throw new Error("Host is not connected");
              }
              const data = await client.request(eff.command);
              if (op === "feed_snapshot" && !Array.isArray(data)) {
                throw new Error("Invalid feed_snapshot response");
              }
              if (
                op === "host_info" &&
                (!data || typeof data !== "object" || !Array.isArray((data as RemoteHostInfo).chats))
              ) {
                throw new Error("Invalid host_info response");
              }
              result = { status: "ok", data };
            } catch (err) {
              logDiagnostic("warn", "refresh", `Failed ${op} for ${eff.hostId}: ${String(err)}`);
              result = {
                status: "err",
                error: {
                  message: err instanceof Error ? err.message : String(err),
                  channelClosed: false,
                },
              };
            }

            const responseKind =
              op === "host_info"
                ? "host_info_response"
                : op === "feed_snapshot"
                  ? "feed_snapshot_response"
                  : null;
            if (!responseKind) return;

            const next = catalogSync.step({
              kind: responseKind,
              hostId: eff.hostId,
              reqId: eff.reqId,
              result,
            });
            await executeCatalogEffects(next, set, get);
          })(),
        );
        break;
      }
    }
  }

  if (pending.length > 0) {
    await Promise.all(pending);
  }
}

function loadSavedPushKinds(): RemotePushType[] {
  try {
    const raw = readStorageItem("nmd:webpush-kinds");
    if (!raw) return [...ALL_REMOTE_PUSH_KINDS];
    const parsed = JSON.parse(raw) as unknown;
    if (!Array.isArray(parsed)) return [...ALL_REMOTE_PUSH_KINDS];
    const valid = parsed.filter((k): k is RemotePushType =>
      ALL_REMOTE_PUSH_KINDS.includes(k as RemotePushType),
    );
    return valid.length > 0 ? valid : [...ALL_REMOTE_PUSH_KINDS];
  } catch {
    return [...ALL_REMOTE_PUSH_KINDS];
  }
}

function extractHashDeepLinkChat(): ActiveChatSelection | null {
  const hash = window.location.hash;

  if (!hash || !hash.startsWith("#chat=")) return null;

  const raw = hash.slice("#chat=".length);
  const sep = raw.indexOf(":");

  if (sep <= 0) return null;

  const hostId = decodeURIComponent(raw.slice(0, sep));
  const chatId = decodeURIComponent(raw.slice(sep + 1));

  window.history.replaceState(null, "", window.location.pathname + window.location.search);

  return hostId && chatId ? { hostId, chatId } : null;
}

function loadSavedTheme(): ThemeMode {
  const raw = readStorageItem("nmd:theme");
  return raw === "light" || raw === "dark" || raw === "system" ? raw : "system";
}

function loadSavedNetworkPref(): NetworkPreference {
  const raw = readStorageItem("nmd:netpref");
  return raw === "lan_only" || raw === "relay_only" || raw === "auto" ? raw : "auto";
}

function applyThemeAttr(theme: ThemeMode): void {
  document.documentElement.setAttribute("data-theme", theme);
}

function extractHashPairingUri(): string | null {
  const hash = window.location.hash;

  if (!hash || !hash.startsWith("#pair=")) return null;

  const fullUrl = window.location.href;
  // Scrub PSK and relay key from address bar & history immediately.
  window.history.replaceState(null, "", window.location.pathname + window.location.search);

  return fullUrl;
}

function updateDocumentBadgeAndNotify(state: AppStoreState): void {
  const needsYou: CrossHostFeedEntry[] = [];

  for (const host of state.hosts) {
    const cache = state.hostData[host.hostId];
    if (!cache) continue;

    for (const entry of cache.feed) {
      if (entry.bucket === "needs_you") {
        needsYou.push({ ...entry, hostId: host.hostId, hostName: host.hostName });
      }
    }
  }

  document.title =
    needsYou.length > 0 ? `(${needsYou.length}) NiuMaDev Remote` : "NiuMaDev Remote";

  if (
    !state.notificationsEnabled ||
    state.webPushEnabled ||
    typeof Notification === "undefined" ||
    Notification.permission !== "granted" ||
    document.visibilityState === "visible"
  ) {
    return;
  }

  for (const item of needsYou) {
    const key = `${item.hostId}:${item.chat.chatId}:${item.blocker?.kind ?? "attn"}`;

    if (notifiedNeedsYouIds.has(key)) continue;
    notifiedNeedsYouIds.add(key);

    try {
      new Notification(
        `${item.hostName} · ${item.chat.customTitle || item.chat.title || "Agent"}`,
        {
          body:
            item.blocker?.kind === "permission"
              ? `Approval needed: ${item.blocker.title}`
              : item.blocker?.kind === "question"
                ? `Question: ${item.blocker.title}`
                : item.blocker?.kind === "artifact_review"
                  ? `Review needed: ${item.blocker.title}`
                  : "Agent needs your attention",
          tag: key,
        },
      );
    } catch {
      // Ignore notification construction failure on unsupported platforms.
    }
  }
}

export const useAppStore = create<AppStoreState>((set, get) => ({
  initialized: false,
  deviceId: "",
  formattedDeviceId: "",
  guestMode: false,
  locale: detectDefaultLocale(),
  theme: loadSavedTheme(),
  globalNetworkPref: loadSavedNetworkPref(),
  notificationsEnabled: readStorageItem("nmd:notify") === "1",
  webPushEnabled: readStorageItem("nmd:webpush") === "1",
  webPushBusy: false,
  webPushKinds: loadSavedPushKinds(),
  lnaPermission: "unsupported",
  pwaUpdatePending: false,

  activeTab: "feed",
  pairingModalOpen: false,
  pendingPairUri: null,

  hosts: [],
  hostStates: {},
  hostData: {},

  selectedChat: null,
  chatRender: null,
  chatLoading: false,
  chatError: null,

  diffModal: null,
  htmlPreview: null,
  subagentDrawer: null,
  bgTaskDrawer: null,
  outlineDrawer: null,
  toast: null,

  bootstrap: async () => {
    if (get().initialized) return;

    applyThemeAttr(get().theme);

    const hashPair = extractHashPairingUri();
    const hashChat = extractHashDeepLinkChat();
    const lna = await queryLocalNetworkPermission();

    const init = await remoteManager.init(
      {
        onStateChange: (hostId, nextState) => {
          set((s) => ({
            hostStates: { ...s.hostStates, [hostId]: nextState },
          }));

          const catalogEffects = catalogSync.step({
            kind: "connection_state_changed",
            hostId,
            state: nextState,
          });
          void executeCatalogEffects(catalogEffects, set, get);

          if (nextState.status === "online" && get().webPushEnabled && !get().guestMode) {
            void get().syncWebPushForHost(hostId);
          }

          const sel = get().selectedChat;
          if (sel && sel.hostId === hostId) {
            const chatEffects = chatSync.step({
              kind: "connection_state_changed",
              state: nextState,
            });
            void executeChatEffects(chatEffects, set, get);
          }

          const subDrawer = get().subagentDrawer;
          if (subDrawer && subDrawer.hostId === hostId) {
            const subEffects = subagentSync.step({
              kind: "connection_state_changed",
              state: nextState,
            });
            void executeSubagentEffects(subEffects, set, get);
          }

          const bgDrawer = get().bgTaskDrawer;
          if (bgDrawer && bgDrawer.hostId === hostId) {
            const bgEffects = bgTaskSync.step({
              kind: "connection_state_changed",
              state: nextState,
            });
            void executeBgTaskEffects(bgEffects, set);
          }
        },
        onHostUpdated: (record) => {
          set((s) => ({
            hosts: s.hosts.some((h) => h.hostId === record.hostId)
              ? s.hosts.map((h) => (h.hostId === record.hostId ? record : h))
              : [...s.hosts, record],
          }));
        },
        onRemoteEvent: (hostId, event) => {
          handleRemoteEvent(hostId, event, set, get);
        },
      },
      get().globalNetworkPref,
      get().guestMode,
    );

    const existingPushSub = get().guestMode ? null : await getExistingPushSubscription();
    const activeWebPush =
      !get().guestMode &&
      Boolean(existingPushSub) &&
      typeof Notification !== "undefined" &&
      Notification.permission === "granted" &&
      readStorageItem("nmd:webpush") !== "0";

    set({
      initialized: true,
      deviceId: init.deviceId,
      formattedDeviceId: init.formattedDeviceId,
      hosts: init.hosts,
      hostData: {},
      lnaPermission: lna,
      webPushEnabled: activeWebPush,
      pairingModalOpen: Boolean(hashPair),
      pendingPairUri: hashPair,
    });

    // Hydrate cached host catalogs immediately for 0ms cold-start UI rendering.
    await Promise.all(
      init.hosts.map((host) => {
        const effects = catalogSync.step({ kind: "register_host", hostId: host.hostId });
        return executeCatalogEffects(effects, set, get);
      }),
    );

    if (hashChat && init.hosts.some((h) => h.hostId === hashChat.hostId)) {
      void get().selectChat(hashChat.hostId, hashChat.chatId);
    }

    if (!swMessageBound && "serviceWorker" in navigator) {
      swMessageBound = true;
      navigator.serviceWorker.addEventListener("message", (event) => {
        const msg = event.data as { type?: string; hostId?: string; chatId?: string } | null;
        if (msg?.type === "nmd:open-chat" && msg.hostId && msg.chatId) {
          void get().selectChat(msg.hostId, msg.chatId);
        }
      });
    }

    // Background idle chat detach after 5 minutes hidden (saves desktop & relay traffic).
    document.addEventListener("visibilitychange", () => {
      if (document.visibilityState === "hidden") {
        if (bgIdleDetachTimer) clearTimeout(bgIdleDetachTimer);

        bgIdleDetachTimer = setTimeout(() => {
          const effects = chatSync.step({ kind: "idle_hidden_timeout" });
          void executeChatEffects(effects, set, get);
        }, IDLE_HIDDEN_DETACH_MS);
      } else {
        if (bgIdleDetachTimer) {
          clearTimeout(bgIdleDetachTimer);
          bgIdleDetachTimer = null;
        }

        const effects = chatSync.step({ kind: "visible_resumed" });
        void executeChatEffects(effects, set, get);
      }
    });
  },

  setActiveTab: (tab) => set({ activeTab: tab }),

  setTheme: (theme) => {
    localStorage.setItem("nmd:theme", theme);
    applyThemeAttr(theme);
    set({ theme });
  },

  setLocale: (locale) => {
    localStorage.setItem("nmd:locale", locale);
    set({ locale });
  },

  setGlobalNetworkPref: (pref) => {
    localStorage.setItem("nmd:netpref", pref);
    remoteManager.setGlobalNetworkPreference(pref);
    set({ globalNetworkPref: pref });
  },

  setGuestMode: async (enabled) => {
    remoteManager.shutdownAll();
    clearAllHostFallbackTimers();
    cancelActiveChatRaf();
    chatSync.reset();
    subagentSync.reset();
    bgTaskSync.reset();
    catalogSync.reset();

    set({
      initialized: false,
      guestMode: enabled,
      hosts: [],
      hostStates: {},
      hostData: {},
      selectedChat: null,
      chatRender: null,
      chatLoading: false,
      chatError: null,
      subagentDrawer: null,
      bgTaskDrawer: null,
      outlineDrawer: null,
    });
    await get().bootstrap();
  },

  setNotificationsEnabled: async (enabled) => {
    if (enabled && typeof Notification !== "undefined" && Notification.permission === "default") {
      const perm = await Notification.requestPermission();
      if (perm !== "granted") {
        set({ notificationsEnabled: false });
        return;
      }
    }

    localStorage.setItem("nmd:notify", enabled ? "1" : "0");
    set({ notificationsEnabled: enabled });
  },

  enableWebPush: async () => {
    if (get().guestMode) {
      get().showToast("error", "Background Web Push is unavailable in Guest Mode.");
      return;
    }

    if (!isWebPushSupported()) {
      get().showToast(
        "error",
        "Web Push is unavailable here. On iOS, add this app to your Home Screen first.",
      );
      return;
    }

    const relayHost = get().hosts.find((h) => Boolean(h.relay?.url));

    if (!relayHost?.relay) {
      get().showToast("error", "Configure a Relay URL on a paired desktop host first.");
      return;
    }

    set({ webPushBusy: true });

    try {
      const perm =
        Notification.permission === "granted"
          ? "granted"
          : await Notification.requestPermission();

      if (perm !== "granted") {
        set({ webPushEnabled: false });
        get().showToast("error", "Notification permission was not granted.");
        return;
      }

      const { subscription: sub } = await ensureBrowserPushSubscriptionForRelay(relayHost.relay);
      const tokenJson = serializePushSubscription(sub);
      const kinds = get().webPushKinds;

      localStorage.setItem("nmd:webpush", "1");
      set({ webPushEnabled: true, notificationsEnabled: true });

      let registeredCount = 0;

      for (const host of get().hosts) {
        if (!host.relay?.url) continue;

        const client = remoteManager.getClient(host.hostId);
        if (!client || client.getState().status !== "online") continue;

        try {
          const { relayUrl: pushRelayUrl } = await resolveWebPushRelay(host.relay);
          const keyBase64 = await getOrCreateHostPushKeyB64(host.hostId);

          await client.request({
            op: "push_register",
            registration: {
              endpoint: buildWebPushRelayEndpoint(pushRelayUrl),
              token: tokenJson,
              environment: "production",
              keyBase64,
              pushTypes: kinds,
            },
          });

          registeredCount += 1;
          logDiagnostic(
            "info",
            "webpush",
            `Registered Web Push on host ${host.hostName} (${pushRelayUrl})`,
          );
        } catch (err) {
          logDiagnostic("warn", "webpush", `push_register failed for ${host.hostId}: ${String(err)}`);
        }
      }

      get().showToast(
        "success",
        registeredCount > 0
          ? `Web Push enabled (${registeredCount} host${registeredCount > 1 ? "s" : ""} registered)`
          : "Web Push enabled (will register automatically when hosts connect)",
      );
    } catch (err) {
      logDiagnostic("error", "webpush", `Enable Web Push failed: ${String(err)}`);
      get().showToast("error", err instanceof Error ? err.message : String(err));
    } finally {
      set({ webPushBusy: false });
    }
  },

  disableWebPush: async () => {
    set({ webPushBusy: true });

    try {
      for (const host of get().hosts) {
        const client = remoteManager.getClient(host.hostId);
        if (client && client.getState().status === "online") {
          await client.request({ op: "push_unregister" }).catch(() => undefined);
        }
      }

      await unsubscribeBrowserPush();
      localStorage.setItem("nmd:webpush", "0");
      set({ webPushEnabled: false });
      get().showToast("info", "Web Push disabled");
    } finally {
      set({ webPushBusy: false });
    }
  },

  sendTestWebPush: async () => {
    const host = get().hosts.find((h) => Boolean(h.relay?.url && h.relay?.accessKey));

    if (!host?.relay) {
      get().showToast("error", "No paired host with Relay URL + Access Key found.");
      return;
    }

    set({ webPushBusy: true });

    try {
      const { subscription: sub, relayUrl: pushRelayUrl } =
        await ensureBrowserPushSubscriptionForRelay(host.relay);
      const tokenJson = serializePushSubscription(sub);
      const keyB64 = await getOrCreateHostPushKeyB64(host.hostId);
      const keyBytes = standardBase64ToBytes(keyB64);

      const client = remoteManager.getClient(host.hostId);
      if (client && client.getState().status === "online") {
        await client.request({
          op: "push_register",
          registration: {
            endpoint: buildWebPushRelayEndpoint(pushRelayUrl),
            token: tokenJson,
            environment: "production",
            keyBase64: keyB64,
            pushTypes: get().webPushKinds,
          },
        });
        logDiagnostic("info", "webpush", `Synced push_register on ${host.hostName} (${pushRelayUrl})`);
      } else {
        logDiagnostic("warn", "webpush", `Host ${host.hostName} not online during test push`);
      }

      const nonce = crypto.getRandomValues(new Uint8Array(12));
      const sealed = sealPushPayloadForTest(
        keyBytes,
        {
          v: 3,
          host: host.hostId,
          chatId: get().selectedChat?.chatId ?? "test",
          pushType: "turn_finished",
          title: `${host.hostName} · 测试推送`,
          body: "端到端加密 Web Push 通道工作正常！",
          at: Date.now(),
        },
        nonce,
      );

      const endpoint = buildWebPushRelayEndpoint(pushRelayUrl);
      const resp = await fetch(endpoint, {
        method: "POST",
        headers: {
          "content-type": "application/json",
          authorization: `Bearer ${host.relay.accessKey}`,
        },
        body: JSON.stringify({
          token: tokenJson,
          environment: "production",
          host: host.hostId,
          sealed,
          collapse: "nmd-test",
        }),
      });

      const bodyText = await resp.text();

      if (resp.ok) {
        logDiagnostic("info", "webpush", `Test push accepted (${resp.status}): ${bodyText}`);
        get().showToast("success", "Test push sent! Check your notifications.");
      } else {
        logDiagnostic("error", "webpush", `Test push failed (HTTP ${resp.status}): ${bodyText}`);
        get().showToast("error", `Test push HTTP ${resp.status}: ${bodyText}`);
      }
    } catch (err) {
      logDiagnostic("error", "webpush", `Test push error: ${String(err)}`);
      get().showToast("error", err instanceof Error ? err.message : String(err));
    } finally {
      set({ webPushBusy: false });
    }
  },

  toggleWebPushKind: async (kind) => {
    const current = get().webPushKinds;
    const exists = current.includes(kind);
    const next = exists ? current.filter((k) => k !== kind) : [...current, kind];

    if (next.length === 0) return;

    localStorage.setItem("nmd:webpush-kinds", JSON.stringify(next));
    set({ webPushKinds: next });

    if (get().webPushEnabled && !get().guestMode) {
      for (const host of get().hosts) {
        void get().syncWebPushForHost(host.hostId);
      }
    }
  },

  syncWebPushForHost: async (hostId) => {
    if (!get().webPushEnabled || get().guestMode) return;

    const host = get().hosts.find((h) => h.hostId === hostId);
    if (!host?.relay?.url) return;

    const client = remoteManager.getClient(hostId);
    if (!client || client.getState().status !== "online") return;

    try {
      const { subscription: sub, relayUrl: pushRelayUrl } =
        await ensureBrowserPushSubscriptionForRelay(host.relay);
      const keyBase64 = await getOrCreateHostPushKeyB64(hostId);

      await client.request({
        op: "push_register",
        registration: {
          endpoint: buildWebPushRelayEndpoint(pushRelayUrl),
          token: serializePushSubscription(sub),
          environment: "production",
          keyBase64,
          pushTypes: get().webPushKinds,
        },
      });

      logDiagnostic(
        "info",
        "webpush",
        `Registered Web Push on host ${host.hostName} (${pushRelayUrl})`,
      );
    } catch (err) {
      logDiagnostic("warn", "webpush", `Failed syncing Web Push on ${hostId}: ${String(err)}`);
    }
  },

  setPwaUpdatePending: (pending) => set({ pwaUpdatePending: pending }),

  refreshLnaPermission: async () => {
    const lna = await queryLocalNetworkPermission();
    set({ lnaPermission: lna });
  },

  openPairingModal: (initialUri = null) =>
    set({ pairingModalOpen: true, pendingPairUri: initialUri }),

  closePairingModal: () => set({ pairingModalOpen: false, pendingPairUri: null }),

  pairWithUri: async (uri) => {
    const record = await remoteManager.pair(uri);
    const lna = await queryLocalNetworkPermission();

    const regEffects = catalogSync.step({ kind: "register_host", hostId: record.hostId });
    void executeCatalogEffects(regEffects, set, get);

    set((s) => ({
      hosts: s.hosts.some((h) => h.hostId === record.hostId)
        ? s.hosts.map((h) => (h.hostId === record.hostId ? record : h))
        : [...s.hosts, record],
      pairingModalOpen: false,
      pendingPairUri: null,
      lnaPermission: lna,
    }));

    return record;
  },

  forgetHost: async (hostId) => {
    const client = remoteManager.getClient(hostId);
    if (client && client.getState().status === "online") {
      await client.request({ op: "push_unregister" }).catch(() => undefined);
    }
    await deleteHostPushKey(hostId).catch(() => undefined);

    const remaining = await remoteManager.forgetHost(hostId);

    const clearSel = get().selectedChat?.hostId === hostId;
    if (clearSel) {
      cancelActiveChatRaf();
      chatSync.reset();
    }

    const clearSubagent = get().subagentDrawer?.hostId === hostId;
    if (clearSubagent) {
      subagentSync.reset();
    }

    const clearBgTask = get().bgTaskDrawer?.hostId === hostId;
    if (clearBgTask) {
      bgTaskSync.reset();
    }

    const forgetEffects = catalogSync.step({ kind: "forget_host", hostId });
    await executeCatalogEffects(forgetEffects, set, get);

    set((s) => {
      const nextStates = { ...s.hostStates };
      const nextData = { ...s.hostData };
      delete nextStates[hostId];
      delete nextData[hostId];

      return {
        hosts: remaining,
        hostStates: nextStates,
        hostData: nextData,
        selectedChat: clearSel ? null : s.selectedChat,
        chatRender: clearSel ? null : s.chatRender,
        chatLoading: clearSel ? false : s.chatLoading,
        chatError: clearSel ? null : s.chatError,
        subagentDrawer: clearSubagent ? null : s.subagentDrawer,
        bgTaskDrawer: clearBgTask ? null : s.bgTaskDrawer,
      };
    });
  },

  renameHost: async (hostId, name) => {
    const updated = await remoteManager.renameHost(hostId, name);
    if (!updated) return;

    set((s) => ({
      hosts: s.hosts.map((h) => (h.hostId === hostId ? updated : h)),
    }));
  },

  updateHostEndpoints: async (hostId, patch) => {
    const updated = await remoteManager.updateHostEndpoints(hostId, patch);
    if (!updated) return;

    set((s) => ({
      hosts: s.hosts.map((h) => (h.hostId === hostId ? updated : h)),
    }));
  },

  retryHost: (hostId) => {
    remoteManager.retryHost(hostId);
  },

  refreshHost: async (hostId) => {
    const client = remoteManager.getClient(hostId);
    if (!client || client.getState().status !== "online") return;

    const connState = client.getState();
    // Ensure catalog engine tracks current online state even if refreshHost is called directly in tests.
    if (catalogSync.hostData(hostId) === null) {
      catalogSync.step({ kind: "register_host", hostId });
      catalogSync.step({ kind: "connection_state_changed", hostId, state: connState });
      clearHostFallbackTimer(hostId);
    }

    const effects = catalogSync.step({ kind: "user_refresh_host", hostId });
    await executeCatalogEffects(effects, set, get);
  },

  selectChat: async (hostId, chatId, isHibernatedHint) => {
    const summary = get().hostData[hostId]?.chats.find((c) => c.chatId === chatId);
    const isHibernated =
      isHibernatedHint ?? summary?.isHibernated ?? catalogSync.isChatHibernated(hostId, chatId);
    const connState = getHostConnState(hostId, get());

    set({
      selectedChat: { hostId, chatId },
      chatRender: null,
      chatLoading: true,
      chatError: null,
      outlineDrawer: null,
    });

    const effects = chatSync.step({
      kind: "open",
      hostId,
      chatId,
      isHibernatedHint: isHibernated,
      connState,
    });

    await executeChatEffects(effects, set, get);
  },

  closeSelectedChat: () => {
    const effects = chatSync.step({ kind: "close" });
    void executeChatEffects(effects, set, get);
    set({ selectedChat: null, chatRender: null, chatLoading: false, chatError: null });
  },

  loadOlderChatPage: async () => {
    const effects = chatSync.step({ kind: "user_load_older" });
    await executeChatEffects(effects, set, get);
  },

  wakeHibernatedChat: async () => {
    const sel = get().selectedChat;
    if (!sel) return false;

    const effects = chatSync.step({ kind: "user_wake" });
    await executeChatEffects(effects, set, get);
    return get().chatError === null && get().selectedChat?.chatId === sel.chatId;
  },

  createChat: async (hostId, workspaceId, providerId, title) => {
    const client = remoteManager.getClient(hostId);
    if (!client) throw new Error("Host offline");

    const summary = await client.request<RemoteChatSummary>({
      op: "chat_create",
      workspaceId,
      providerId,
      title: title?.trim() || undefined,
    });

    await get().refreshHost(hostId);
    await get().selectChat(hostId, summary.chatId, false);
  },

  sendPrompt: async (text, attachments, references, intent) => {
    const sel = get().selectedChat;
    if (!sel) return;

    const effects = chatSync.step({
      kind: "user_submit_prompt",
      text,
      attachments,
      references,
      intent,
    });

    await executeChatEffects(effects, set, get, true);
  },

  cancelTurn: async () => {
    const sel = get().selectedChat;
    if (!sel) return;

    const client = remoteManager.getClient(sel.hostId);
    await client?.request({ op: "turn_cancel", chatId: sel.chatId });
  },

  respondPermission: async (hostId, chatId, requestId, optionId) => {
    const client = remoteManager.getClient(hostId);
    if (!client) return;

    await client.request({
      op: "permission_respond",
      chatId,
      requestId,
      optionId,
    });

    const effects = catalogSync.step({ kind: "user_refresh_feed", hostId });
    void executeCatalogEffects(effects, set, get);
  },

  respondQuestion: async (hostId, chatId, requestId, answers) => {
    const client = remoteManager.getClient(hostId);
    if (!client) return;

    await client.request({
      op: "question_respond",
      chatId,
      requestId,
      answers,
    });

    const effects = catalogSync.step({ kind: "user_refresh_feed", hostId });
    void executeCatalogEffects(effects, set, get);
  },

  respondUrlElicitation: async (hostId, chatId, requestId, action) => {
    const client = remoteManager.getClient(hostId);
    if (!client) return;

    await client.request({
      op: "url_elicitation_respond",
      chatId,
      requestId,
      action,
    });

    const effects = catalogSync.step({ kind: "user_refresh_feed", hostId });
    void executeCatalogEffects(effects, set, get);
  },

  reviewArtifact: async (hostId, chatId, artifactId, action) => {
    const client = remoteManager.getClient(hostId);
    if (!client) return;

    await client.request({
      op: "artifact_review",
      chatId,
      artifactId,
      action,
    });

    const effects = catalogSync.step({ kind: "user_refresh_feed", hostId });
    void executeCatalogEffects(effects, set, get);
  },

  setConfigOption: async (configId, value) => {
    const sel = get().selectedChat;
    if (!sel) return;

    const client = remoteManager.getClient(sel.hostId);
    await client?.request({ op: "config_set", chatId: sel.chatId, configId, value });
  },

  queueAction: async (op, extra = {}) => {
    const sel = get().selectedChat;
    if (!sel) return;

    const client = remoteManager.getClient(sel.hostId);
    await client?.request({ op, chatId: sel.chatId, ...extra });
  },

  chatLifecycleAction: async (op, extra = {}) => {
    const sel = get().selectedChat;
    if (!sel) return;

    const client = remoteManager.getClient(sel.hostId);
    if (!client) return;

    const res = await client.request<RemoteChatSummary | unknown>({
      op,
      chatId: sel.chatId,
      ...extra,
    });

    if (op === "chat_delete") {
      const delEffects = catalogSync.step({
        kind: "delete_chat_local",
        hostId: sel.hostId,
        chatId: sel.chatId,
      });
      await executeCatalogEffects(delEffects, set, get);
    }

    await get().refreshHost(sel.hostId);

    if (op === "chat_delete" || op === "chat_archive") {
      get().closeSelectedChat();
    } else if (op === "chat_fork" && res && typeof res === "object" && "chatId" in res) {
      await get().selectChat(sel.hostId, String((res as RemoteChatSummary).chatId), false);
    } else if (op === "chat_hibernate") {
      await get().selectChat(sel.hostId, sel.chatId, true);
    }
  },

  openDiffModal: (title, diff) => set({ diffModal: { title, diff } }),
  closeDiffModal: () => set({ diffModal: null }),

  openHtmlPreview: async (hostId, renderId, title = "HTML Preview") => {
    set({
      htmlPreview: { hostId, renderId, title, html: null, isLoading: true, error: null },
    });

    try {
      const client = remoteManager.getClient(hostId);
      if (!client) throw new Error("Host offline");

      const res = await client.downloadHtmlRender(renderId);

      set({
        htmlPreview: {
          hostId,
          renderId,
          title: res.title || title,
          html: res.html,
          isLoading: false,
          error: null,
        },
      });
    } catch (err) {
      set((s) => ({
        htmlPreview: s.htmlPreview
          ? { ...s.htmlPreview, isLoading: false, error: String(err) }
          : null,
      }));
    }
  },

  closeHtmlPreview: () => set({ htmlPreview: null }),

  openSubagent: async (hostId, chatId, subagentId) => {
    const connState = getHostConnState(hostId, get());
    const effects = subagentSync.step({
      kind: "open",
      hostId,
      chatId,
      subagentId,
      connState,
    });
    await executeSubagentEffects(effects, set, get);
  },

  loadOlderSubagentPage: async () => {
    const effects = subagentSync.step({ kind: "user_load_older" });
    await executeSubagentEffects(effects, set, get);
  },

  stopSubagent: async () => {
    const drawer = get().subagentDrawer;
    if (!drawer) return;

    const client = remoteManager.getClient(drawer.hostId);
    await client?.request({
      op: "subagent_stop",
      chatId: drawer.chatId,
      subagentId: drawer.subagentId,
    });
  },

  closeSubagent: () => {
    const effects = subagentSync.step({ kind: "close" });
    void executeSubagentEffects(effects, set, get);
  },

  openBgTask: async (hostId, chatId, taskId) => {
    const connState = getHostConnState(hostId, get());
    const effects = bgTaskSync.step({
      kind: "open",
      hostId,
      chatId,
      taskId,
      connState,
    });
    await executeBgTaskEffects(effects, set);
  },

  stopBgTask: async () => {
    const drawer = get().bgTaskDrawer;
    if (!drawer) return;

    const client = remoteManager.getClient(drawer.hostId);
    await client?.request({
      op: "background_task_stop",
      chatId: drawer.chatId,
      taskId: drawer.taskId,
    });
  },

  closeBgTask: () => {
    const effects = bgTaskSync.step({ kind: "close" });
    void executeBgTaskEffects(effects, set);
  },

  openOutline: async () => {
    const sel = get().selectedChat;
    if (!sel) return;

    const client = remoteManager.getClient(sel.hostId);
    if (!client) return;

    try {
      const outline = await client.request<ConversationOutline>({
        op: "chat_outline",
        chatId: sel.chatId,
      });
      set({ outlineDrawer: outline });
    } catch (err) {
      get().showToast("error", String(err));
    }
  },

  closeOutline: () => set({ outlineDrawer: null }),

  showToast: (tone, text) => {
    set({ toast: { tone, text } });
    setTimeout(() => {
      if (get().toast?.text === text) {
        set({ toast: null });
      }
    }, 4_000);
  },

  clearToast: () => set({ toast: null }),
}));

function handleRemoteEvent(
  hostId: string,
  event: RemoteEvent,
  set: StoreSet,
  get: StoreGet,
): void {
  switch (event.type) {
    case "host_ready": {
      clearHostFallbackTimer(hostId);
      const effects = catalogSync.step({ kind: "incoming_event", hostId, event });
      void executeCatalogEffects(effects, set, get);
      break;
    }

    case "workspaces_changed":
    case "providers_changed":
    case "provider_quotas":
    case "chat_deleted": {
      const effects = catalogSync.step({ kind: "incoming_event", hostId, event });
      void executeCatalogEffects(effects, set, get);
      break;
    }

    case "chat_summary_changed": {
      const catalogEffects = catalogSync.step({ kind: "incoming_event", hostId, event });
      void executeCatalogEffects(catalogEffects, set, get);

      const sel = get().selectedChat;
      if (sel && sel.hostId === hostId && sel.chatId === event.summary.chatId) {
        const chatEffects = chatSync.step({ kind: "incoming_event", event });
        void executeChatEffects(chatEffects, set, get);
      }
      break;
    }

    case "chat_snapshot":
    case "chat_patch": {
      const sel = get().selectedChat;
      if (sel && sel.hostId === hostId) {
        const effects = chatSync.step({ kind: "incoming_event", event });
        void executeChatEffects(effects, set, get);
      }
      break;
    }

    case "subagent_patch":
    case "subagent_summary_updated":
    case "subagent_rebound": {
      const drawer = get().subagentDrawer;
      if (drawer && drawer.hostId === hostId) {
        const effects = subagentSync.step({ kind: "incoming_event", event });
        void executeSubagentEffects(effects, set, get);
      }
      break;
    }

    case "background_task_output": {
      const drawer = get().bgTaskDrawer;
      if (drawer && drawer.hostId === hostId) {
        const effects = bgTaskSync.step({ kind: "incoming_event", event });
        void executeBgTaskEffects(effects, set);
      }
      break;
    }

    default:
      break;
  }
}
