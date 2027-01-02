import { create } from "zustand";
import { type Locale, detectDefaultLocale } from "../i18n";
import {
  type BackgroundTaskOutputSnapshot,
  type BackgroundTaskSyncEffect,
  type BlobRef,
  type CachedHostCatalog,
  type CatalogSyncEffect,
  type ChatRenderPayload,
  type ChatSyncEffect,
  type ConversationOutline,
  type DiscoveredProviderModel,
  type FileReference,
  type ProviderQuotaSnapshot,
  REMOTE_PROTOCOL_MAJOR,
  type RemoteBackgroundTaskOutputPage,
  type RemoteChatSummary,
  type RemoteComposerMetaPayload,
  type RemoteEvent,
  type RemoteFeedEntry,
  type RemoteHostInfo,
  type RemoteItemDetailField,
  type RemoteProviderModelsPayload,
  type RemotePushType,
  type RemoteTranscriptItemDetail,
  type SubagentRenderPayload,
  type SubagentSummary,
  type SubagentSyncEffect,
  type SyncPageConfig,
  type SyncRpcError,
  type ToolDiff,
} from "../protocol/generated";
import {
  ALL_REMOTE_PUSH_KINDS,
  type NetworkPreference,
  type PairedHostRecord,
  getRelayUrls,
} from "../protocol/types";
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
  PushRegistrationTracker,
  buildWebPushRelayEndpoint,
  computeWebPushFingerprint,
  ensureBrowserPushSubscriptionForRelay,
  getExistingPushSubscription,
  isWebPushSupported,
  resolveWebPushRelay,
  serializePushSubscription,
  unsubscribeBrowserPush,
} from "../transport/webPush";
import {
  WasmBackgroundTaskSyncEngine,
  WasmChatSyncEngine,
  WasmHostCatalogSyncEngine,
  WasmSubagentSyncEngine,
  ensureWasmReady,
  parsePairingUri,
  sealPushPayloadJson,
} from "../wasm/loader";

export type ThemeMode = "system" | "light" | "dark";
export type MainTab = "feed" | "hosts" | "settings";

export type HostCache = CachedHostCatalog;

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
  isLoading?: boolean;
  error?: string | null;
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
  providerModelsByHost: Record<string, Record<string, DiscoveredProviderModel[]>>;
  mergedFeed: CrossHostFeedEntry[];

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
    update: {
      manualLanAddresses?: string[];
      lanWssUrls?: string[];
      networkPreference?: NetworkPreference | undefined;
    },
  ) => Promise<void>;
  retryHost: (hostId: string) => void;
  refreshHost: (hostId: string) => Promise<void>;
  loadMoreChats: (hostId: string, limit?: number) => Promise<boolean>;
  loadProviderModels: (hostId: string, providerId?: string) => Promise<Record<string, DiscoveredProviderModel[]>>;
  updateProviderQuotas: (hostId: string, quotas: ProviderQuotaSnapshot[]) => Promise<void>;

  selectChat: (hostId: string, chatId: string, isHibernated?: boolean) => Promise<void>;
  closeSelectedChat: () => void;
  reloadSelectedChat: () => Promise<void>;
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

  openDiffModal: (
    title: string,
    diff: ToolDiff,
    context?: { hostId: string; chatId: string; itemId?: string },
  ) => void;
  closeDiffModal: () => void;
  loadItemDetails: (
    hostId: string,
    chatId: string,
    itemIds: string[],
    fields: RemoteItemDetailField[],
    subagentId?: string,
  ) => Promise<void>;
  openHtmlPreview: (hostId: string, renderId: string, title?: string) => Promise<void>;
  closeHtmlPreview: () => void;
  openSubagent: (hostId: string, chatId: string, subagentId: string) => Promise<void>;
  loadOlderSubagentPage: () => Promise<void>;
  stopSubagent: () => Promise<void>;
  closeSubagent: () => void;
  openBgTask: (hostId: string, chatId: string, taskId: string) => Promise<void>;
  refreshBgTask: () => Promise<void>;
  loadEarlierBgTaskOutput: () => Promise<void>;
  stopBgTask: () => Promise<void>;
  closeBgTask: () => void;
  openOutline: () => Promise<void>;
  closeOutline: () => void;
  showToast: (tone: "info" | "error" | "success", text: string) => void;
  clearToast: () => void;
}

type StoreSet = (fn: (s: AppStoreState) => Partial<AppStoreState>) => void;
type StoreGet = () => AppStoreState;

const WEB_SYNC_PAGE_CONFIG: SyncPageConfig = {
  initialPageSize: 80,
  olderPageSize: 80,
};
const IDLE_HIDDEN_DETACH_MS = 5 * 60 * 1_000;

type SyncRpcResult<T> = { status: "ok"; data: T } | { status: "err"; error: SyncRpcError };

let chatSyncEngine: WasmChatSyncEngine | null = null;
let subagentSyncEngine: WasmSubagentSyncEngine | null = null;
let bgTaskSyncEngine: WasmBackgroundTaskSyncEngine | null = null;
let catalogSyncEngine: WasmHostCatalogSyncEngine | null = null;

let activeSubagentTarget: { hostId: string; chatId: string } | null = null;
let activeBgTaskTarget: { hostId: string; chatId: string; taskId: string } | null = null;

const pushRegistrationTracker = new PushRegistrationTracker();
const pushRetryTimers = new Map<string, ReturnType<typeof setTimeout>>();

function clearPushRetryTimer(hostId: string): void {
  const timer = pushRetryTimers.get(hostId);
  if (timer !== undefined) {
    clearTimeout(timer);
    pushRetryTimers.delete(hostId);
  }
}

function clearAllPushRetryTimers(): void {
  for (const timer of pushRetryTimers.values()) {
    clearTimeout(timer);
  }
  pushRetryTimers.clear();
}

function getChatSync(): WasmChatSyncEngine {
  if (!chatSyncEngine) {
    chatSyncEngine = new WasmChatSyncEngine(
      WEB_SYNC_PAGE_CONFIG.initialPageSize,
      WEB_SYNC_PAGE_CONFIG.olderPageSize,
    );
  }
  return chatSyncEngine;
}

function stepChatSync(input: Record<string, unknown>): ChatSyncEffect[] {
  return JSON.parse(getChatSync().stepJson(JSON.stringify(input))) as ChatSyncEffect[];
}

function readChatRenderState(): {
  render: ChatRenderPayload | null;
  loading: boolean;
  error: string | null;
} {
  if (!chatSyncEngine) {
    return { render: null, loading: false, error: null };
  }
  const payload = JSON.parse(chatSyncEngine.renderPayloadJson()) as ChatRenderPayload;
  const hasReplica = chatSyncEngine.revision() !== undefined;
  return {
    render: payload.chatId && hasReplica ? payload : null,
    loading: payload.isLoading,
    error: payload.errorMessage ?? null,
  };
}

function resetChatSync(): void {
  chatSyncEngine?.free();
  chatSyncEngine = null;
}

function getSubagentSync(): WasmSubagentSyncEngine {
  if (!subagentSyncEngine) {
    subagentSyncEngine = new WasmSubagentSyncEngine(
      WEB_SYNC_PAGE_CONFIG.initialPageSize,
      WEB_SYNC_PAGE_CONFIG.olderPageSize,
    );
  }
  return subagentSyncEngine;
}

function stepSubagentSync(input: Record<string, unknown>): SubagentSyncEffect[] {
  if (input.kind === "open") {
    activeSubagentTarget = {
      hostId: String(input.hostId),
      chatId: String(input.chatId),
    };
  } else if (input.kind === "close") {
    activeSubagentTarget = null;
  }
  return JSON.parse(getSubagentSync().stepJson(JSON.stringify(input))) as SubagentSyncEffect[];
}

function readSubagentDrawerState(): SubagentDrawerState | null {
  if (!subagentSyncEngine || !activeSubagentTarget) return null;
  const raw = subagentSyncEngine.renderPayloadJson();
  const parsed = JSON.parse(raw) as SubagentRenderPayload;
  const hasReplica =
    parsed.revision > 0 ||
    parsed.rows.length > 0 ||
    parsed.totalItems > 0 ||
    (!parsed.isLoading && !parsed.errorMessage && parsed.summary !== null);
  return {
    hostId: activeSubagentTarget.hostId,
    chatId: activeSubagentTarget.chatId,
    subagentId: parsed.subagentId,
    summary: parsed.summary ?? null,
    rowsJson: hasReplica ? raw : null,
    hasOlder: parsed.hasOlder,
    isLoading: parsed.isLoading,
    error: parsed.errorMessage ?? null,
  };
}

function resetSubagentSync(): void {
  activeSubagentTarget = null;
  subagentSyncEngine?.free();
  subagentSyncEngine = null;
}

function getBgTaskSync(): WasmBackgroundTaskSyncEngine {
  if (!bgTaskSyncEngine) {
    bgTaskSyncEngine = new WasmBackgroundTaskSyncEngine();
  }
  return bgTaskSyncEngine;
}

function stepBgTaskSync(input: Record<string, unknown>): BackgroundTaskSyncEffect[] {
  if (input.kind === "open") {
    activeBgTaskTarget = {
      hostId: String(input.hostId),
      chatId: String(input.chatId),
      taskId: String(input.taskId),
    };
  } else if (input.kind === "close") {
    activeBgTaskTarget = null;
  }
  return JSON.parse(getBgTaskSync().stepJson(JSON.stringify(input))) as BackgroundTaskSyncEffect[];
}

function readBgTaskDrawerState(): BgTaskDrawerState | null {
  if (!bgTaskSyncEngine || !activeBgTaskTarget) return null;
  const raw = bgTaskSyncEngine.snapshotJson();
  const parsed = raw !== "{}" ? (JSON.parse(raw) as BackgroundTaskOutputSnapshot) : null;
  return {
    hostId: activeBgTaskTarget.hostId,
    chatId: activeBgTaskTarget.chatId,
    taskId: activeBgTaskTarget.taskId,
    snapshot: parsed,
    isLoading: bgTaskSyncEngine.isLoading(),
    error: bgTaskSyncEngine.errorMessage() ?? null,
  };
}

function resetBgTaskSync(): void {
  activeBgTaskTarget = null;
  bgTaskSyncEngine?.free();
  bgTaskSyncEngine = null;
}

function getCatalogSync(): WasmHostCatalogSyncEngine {
  if (!catalogSyncEngine) {
    catalogSyncEngine = new WasmHostCatalogSyncEngine();
  }
  return catalogSyncEngine;
}

function stepCatalogSync(input: Record<string, unknown>): CatalogSyncEffect[] {
  return JSON.parse(getCatalogSync().stepJson(JSON.stringify(input))) as CatalogSyncEffect[];
}

function readCatalogHostData(hostId: string): HostCache | null {
  if (!catalogSyncEngine) return null;
  const raw = catalogSyncEngine.hostDataJson(hostId);
  if (!raw) return null;
  const parsed = JSON.parse(raw) as Partial<HostCache>;
  return {
    workspaces: parsed.workspaces ?? [],
    providers: parsed.providers ?? [],
    providerQuotas: parsed.providerQuotas ?? [],
    chats: parsed.chats ?? [],
    hasMoreChats: parsed.hasMoreChats,
    feed: parsed.feed ?? [],
    botsEnabled: parsed.botsEnabled,
    bots: parsed.bots,
    catalogCursor: parsed.catalogCursor,
  };
}

function computeMergedFeed(hosts: PairedHostRecord[]): CrossHostFeedEntry[] {
  if (!catalogSyncEngine) return [];
  const hostNames: Record<string, string> = {};
  for (const host of hosts) {
    hostNames[host.hostId] = host.hostName;
  }
  return JSON.parse(
    catalogSyncEngine.mergedFeedJson(JSON.stringify(hostNames)),
  ) as CrossHostFeedEntry[];
}

function resetCatalogSync(): void {
  catalogSyncEngine?.free();
  catalogSyncEngine = null;
}

function isChannelClosedError(err: unknown): boolean {
  if (!(err instanceof Error)) return false;
  return (
    err.message.startsWith("connection closed (") ||
    err.message === "Host is not connected" ||
    err.message === "Host is offline" ||
    err.message === "Host offline" ||
    err.message === "client shut down"
  );
}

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
  cache: CachedHostCatalog,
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
    chats: cache.chats,
    hasMoreChats: cache.hasMoreChats,
    botsEnabled: cache.botsEnabled,
    bots: cache.bots,
    catalogCursor: cache.catalogCursor,
  };
}

const inFlightComposerMeta = new Set<string>();

function maybeLoadComposerMeta(
  render: ChatRenderPayload | null,
  set: StoreSet,
  get: StoreGet,
): void {
  if (!render?.slots?.composerMetaOmitted) return;
  const sel = get().selectedChat;
  if (!sel || sel.chatId !== render.chatId) return;
  const client = remoteManager.getClient(sel.hostId);
  if (!client) return;

  const key = `${sel.hostId}:${sel.chatId}:${render.slots.composerMetaHash ?? ""}`;
  if (inFlightComposerMeta.has(key)) return;
  inFlightComposerMeta.add(key);

  void client
    .request<RemoteComposerMetaPayload>({
      op: "chat_get_composer_meta",
      chatId: sel.chatId,
    })
    .then((meta) => {
      const current = get().selectedChat;
      if (!current || current.hostId !== sel.hostId || current.chatId !== sel.chatId) return;
      const effects = stepChatSync({ kind: "apply_composer_meta", meta });
      return executeChatEffects(effects, set, get);
    })
    .catch((err) => {
      logDiagnostic("warn", "l2", `Failed loading composer meta for ${sel.chatId}: ${String(err)}`);
    })
    .finally(() => {
      inFlightComposerMeta.delete(key);
    });
}

function flushChatRenderState(set: StoreSet, get: StoreGet, immediate: boolean): void {
  if (immediate) {
    cancelActiveChatRaf();
    const snap = readChatRenderState();
    set(() => ({ chatRender: snap.render, chatLoading: snap.loading, chatError: snap.error }));
    maybeLoadComposerMeta(snap.render, set, get);
    return;
  }

  if (activeChatRaf !== null) return;

  activeChatRaf = requestAnimationFrame(() => {
    activeChatRaf = null;
    const snap = readChatRenderState();
    set(() => ({ chatRender: snap.render, chatLoading: snap.loading, chatError: snap.error }));
    maybeLoadComposerMeta(snap.render, set, get);
  });
}

async function executeChatEffects(
  effects: ChatSyncEffect[],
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
            let next: ChatSyncEffect[];
            try {
              next = stepChatSync({
                kind: "cache_loaded",
                epoch: eff.epoch,
                snapshot: snapshotObj,
              });
            } catch {
              void evictCachedChatSnapshot(eff.hostId, eff.chatId);
              next = stepChatSync({
                kind: "cache_loaded",
                epoch: eff.epoch,
                snapshot: null,
              });
            }
            await executeChatEffects(next, set, get, throwOnPromptAbort);
          })(),
        );
        break;
      }

      case "write_chat_cache": {
        const snapJson = JSON.stringify(eff.snapshot);
        const revision = Number(eff.snapshot.cursor?.revision ?? 0);
        void saveCachedChatSnapshot(eff.hostId, eff.chatId, snapJson, revision);
        break;
      }

      case "send_fire_and_forget": {
        const client = remoteManager.getClient(eff.hostId);
        void client?.request(eff.command).catch(() => undefined);
        break;
      }

      case "emit_render_state": {
        flushChatRenderState(set, get, eff.immediate);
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
        const op = eff.command.op;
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
          let result: SyncRpcResult<unknown>;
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
                channelClosed: isChannelClosedError(err),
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

          let next: ChatSyncEffect[];
          try {
            next = stepChatSync({
              kind: responseKind,
              reqId: eff.reqId,
              result: payload,
            });
          } catch (decodeErr) {
            next = stepChatSync({
              kind: responseKind,
              reqId: eff.reqId,
              result: {
                status: "err",
                error: {
                  message: decodeErr instanceof Error ? decodeErr.message : String(decodeErr),
                  channelClosed: false,
                },
              },
            });
          }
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
  effects: SubagentSyncEffect[],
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
        set(() => ({ subagentDrawer: readSubagentDrawerState() }));
        break;
      }
      case "notify_error": {
        get().showToast("error", eff.message);
        break;
      }
      case "send_rpc": {
        const op = eff.command.op;
        const client = remoteManager.getClient(eff.hostId);

        pending.push(
          (async () => {
            let result: SyncRpcResult<unknown>;
            try {
              if (!client) throw new Error("Host offline");
              const data = await client.request(eff.command);
              result = { status: "ok", data };
            } catch (err) {
              result = {
                status: "err",
                error: {
                  message: err instanceof Error ? err.message : String(err),
                  channelClosed: isChannelClosedError(err),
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

            let next: SubagentSyncEffect[];
            try {
              next = stepSubagentSync({
                kind: responseKind,
                reqId: eff.reqId,
                result,
              });
            } catch (decodeErr) {
              next = stepSubagentSync({
                kind: responseKind,
                reqId: eff.reqId,
                result: {
                  status: "err",
                  error: {
                    message: decodeErr instanceof Error ? decodeErr.message : String(decodeErr),
                    channelClosed: false,
                  },
                },
              });
            }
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
  effects: BackgroundTaskSyncEffect[],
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
        set(() => ({ bgTaskDrawer: readBgTaskDrawerState() }));
        break;
      }
      case "send_rpc": {
        const client = remoteManager.getClient(eff.hostId);
        pending.push(
          (async () => {
            let result: SyncRpcResult<unknown>;
            try {
              if (!client) throw new Error("Host offline");
              const data = await client.request(eff.command);
              result = { status: "ok", data };
            } catch (err) {
              result = {
                status: "err",
                error: {
                  message: err instanceof Error ? err.message : String(err),
                  channelClosed: isChannelClosedError(err),
                },
              };
            }

            let next: BackgroundTaskSyncEffect[];
            try {
              next = stepBgTaskSync({
                kind: "attach_response",
                reqId: eff.reqId,
                result,
              });
            } catch (decodeErr) {
              next = stepBgTaskSync({
                kind: "attach_response",
                reqId: eff.reqId,
                result: {
                  status: "err",
                  error: {
                    message: decodeErr instanceof Error ? decodeErr.message : String(decodeErr),
                    channelClosed: false,
                  },
                },
              });
            }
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
  effects: CatalogSyncEffect[],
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
            const mapped: CachedHostCatalog | null = cached
              ? {
                  workspaces: cached.info.workspaces,
                  providers: cached.info.providers,
                  providerQuotas: [],
                  chats: cached.info.chats,
                  hasMoreChats: cached.info.hasMoreChats,
                  feed: cached.feed,
                  botsEnabled: cached.info.botsEnabled,
                  bots: cached.info.bots,
                  catalogCursor: cached.info.catalogCursor,
                }
              : null;

            let next: CatalogSyncEffect[];
            try {
              next = stepCatalogSync({
                kind: "cache_loaded",
                hostId: eff.hostId,
                cached: mapped,
              });
            } catch {
              next = stepCatalogSync({
                kind: "cache_loaded",
                hostId: eff.hostId,
                cached: null,
              });
            }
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
          const next = stepCatalogSync({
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
        const updateHostData = Boolean(eff.hostId && (eff.hostDataChanged || eff.feedChanged));
        const updateFeed = eff.feedChanged || eff.hostsChanged;
        if (updateHostData || updateFeed) {
          set((s) => {
            const nextState: Partial<AppStoreState> = {};
            if (updateHostData && eff.hostId) {
              const updated = readCatalogHostData(eff.hostId);
              const nextData = { ...s.hostData };
              if (updated) {
                nextData[eff.hostId] = updated;
              } else {
                delete nextData[eff.hostId];
              }
              nextState.hostData = nextData;
            }
            if (updateFeed) {
              nextState.mergedFeed = computeMergedFeed(s.hosts);
            }
            return nextState;
          });
        }
        if (eff.feedChanged) {
          updateDocumentBadgeAndNotify(get());
        }
        break;
      }

      case "send_rpc": {
        const op = eff.command.op;
        const client = remoteManager.getClient(eff.hostId);

        pending.push(
          (async () => {
            let result: SyncRpcResult<unknown>;
            try {
              if (!client || client.getState().status !== "online") {
                throw new Error("Host is not connected");
              }
              const data = await client.request(eff.command);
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
                  channelClosed: isChannelClosedError(err),
                },
              };
            }

            const responseKind = op === "host_info" ? "host_info_response" : null;
            if (!responseKind) return;

            let next: CatalogSyncEffect[];
            try {
              next = stepCatalogSync({
                kind: responseKind,
                hostId: eff.hostId,
                reqId: eff.reqId,
                result,
              });
            } catch (decodeErr) {
              next = stepCatalogSync({
                kind: responseKind,
                hostId: eff.hostId,
                reqId: eff.reqId,
                result: {
                  status: "err",
                  error: {
                    message: decodeErr instanceof Error ? decodeErr.message : String(decodeErr),
                    channelClosed: false,
                  },
                },
              });
            }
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

  if (!hash) return null;

  const fullUrl = window.location.href || hash;

  try {
    parsePairingUri(fullUrl);
  } catch {
    return null;
  }

  // Scrub PSK and relay key from address bar & history immediately.
  window.history.replaceState(null, "", window.location.pathname + window.location.search);

  return fullUrl;
}

function updateDocumentBadgeAndNotify(state: AppStoreState): void {
  const needsYou = state.mergedFeed.filter((entry) => entry.bucket === "needs_you");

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
  providerModelsByHost: {},
  mergedFeed: [],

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

    await ensureWasmReady();

    const hashPair = extractHashPairingUri();
    const hashChat = extractHashDeepLinkChat();
    const lna = await queryLocalNetworkPermission();

    const init = await remoteManager.init(
      {
        onStateChange: (hostId, nextState) => {
          set((s) => ({
            hostStates: { ...s.hostStates, [hostId]: nextState },
          }));

          const catalogEffects = stepCatalogSync({
            kind: "connection_state_changed",
            hostId,
            state: nextState,
          });
          void executeCatalogEffects(catalogEffects, set, get);

          if (nextState.status === "online") {
            if (
              !get().guestMode &&
              (get().webPushEnabled ||
                Boolean(pushRegistrationTracker.getHostState(hostId)?.lastRegisteredFingerprint))
            ) {
              void get().syncWebPushForHost(hostId);
            }
          } else {
            clearPushRetryTimer(hostId);
            pushRegistrationTracker.onHostOffline(hostId);
          }

          const sel = get().selectedChat;
          if (sel && sel.hostId === hostId) {
            const chatEffects = stepChatSync({
              kind: "connection_state_changed",
              state: nextState,
            });
            void executeChatEffects(chatEffects, set, get);
          }

          const subDrawer = get().subagentDrawer;
          if (subDrawer && subDrawer.hostId === hostId) {
            const subEffects = stepSubagentSync({
              kind: "connection_state_changed",
              state: nextState,
            });
            void executeSubagentEffects(subEffects, set, get);
          }

          const bgDrawer = get().bgTaskDrawer;
          if (bgDrawer && bgDrawer.hostId === hostId) {
            const bgEffects = stepBgTaskSync({
              kind: "connection_state_changed",
              state: nextState,
            });
            void executeBgTaskEffects(bgEffects, set);
          }
        },
        onSessionResumed: (hostId) => {
          const catalogEffects = stepCatalogSync({
            kind: "session_resumed",
            hostId,
          });
          void executeCatalogEffects(catalogEffects, set, get);
        },
        onHostUpdated: (record) => {
          set((s) => {
            const nextHosts = s.hosts.some((h) => h.hostId === record.hostId)
              ? s.hosts.map((h) => (h.hostId === record.hostId ? record : h))
              : [...s.hosts, record];
            return {
              hosts: nextHosts,
              mergedFeed: computeMergedFeed(nextHosts),
            };
          });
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
      mergedFeed: [],
      lnaPermission: lna,
      webPushEnabled: activeWebPush,
      pairingModalOpen: Boolean(hashPair),
      pendingPairUri: hashPair,
    });

    // Load cached host catalogs immediately for 0ms cold-start UI rendering.
    await Promise.all(
      init.hosts.map((host) => {
        const effects = stepCatalogSync({ kind: "register_host", hostId: host.hostId });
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
          if (!chatSyncEngine) return;
          const effects = stepChatSync({ kind: "idle_hidden_timeout" });
          void executeChatEffects(effects, set, get);
        }, IDLE_HIDDEN_DETACH_MS);
      } else {
        if (bgIdleDetachTimer) {
          clearTimeout(bgIdleDetachTimer);
          bgIdleDetachTimer = null;
        }

        if (!chatSyncEngine) return;
        const effects = stepChatSync({ kind: "visible_resumed" });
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
    clearAllPushRetryTimers();
    pushRegistrationTracker.resetAll();
    cancelActiveChatRaf();
    resetChatSync();
    resetSubagentSync();
    resetBgTaskSync();
    resetCatalogSync();

    set({
      initialized: false,
      guestMode: enabled,
      hosts: [],
      hostStates: {},
      hostData: {},
      mergedFeed: [],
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

      await ensureWasmReady();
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

        const relayUrls = getRelayUrls(host.relay);
        const fingerprint = computeWebPushFingerprint(tokenJson, kinds, "production", relayUrls);
        const plan = pushRegistrationTracker.planHost(host.hostId, fingerprint, true, Date.now());

        if (plan.action === "no_op") {
          registeredCount += 1;
          continue;
        }

        if (plan.action !== "register") continue;

        pushRegistrationTracker.markInFlight(host.hostId, plan);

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

          clearPushRetryTimer(host.hostId);
          pushRegistrationTracker.recordSuccess(host.hostId, plan);
          registeredCount += 1;
          logDiagnostic(
            "info",
            "webpush",
            `Registered Web Push on host ${host.hostName} (${pushRelayUrl})`,
          );
        } catch (err) {
          const retryDelayMs = pushRegistrationTracker.recordFailure(host.hostId, plan, Date.now());
          if (retryDelayMs !== null) {
            clearPushRetryTimer(host.hostId);
            const timer = setTimeout(() => {
              pushRetryTimers.delete(host.hostId);
              void get().syncWebPushForHost(host.hostId);
            }, retryDelayMs);
            pushRetryTimers.set(host.hostId, timer);
          }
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
      clearAllPushRetryTimers();

      for (const host of get().hosts) {
        const client = remoteManager.getClient(host.hostId);
        if (client && client.getState().status === "online") {
          await client.request({ op: "push_unregister" }).catch(() => undefined);
        }
      }

      pushRegistrationTracker.resetAll();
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
      await ensureWasmReady();
      const { subscription: sub, relayUrl: pushRelayUrl } =
        await ensureBrowserPushSubscriptionForRelay(host.relay);
      const tokenJson = serializePushSubscription(sub);
      const keyB64 = await getOrCreateHostPushKeyB64(host.hostId);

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

      const sealed = sealPushPayloadJson(
        JSON.stringify({
          v: 3,
          host: host.hostId,
          chatId: get().selectedChat?.chatId ?? "test",
          pushType: "turn_finished",
          title: `${host.hostName} · 测试推送`,
          body: "端到端加密 Web Push 通道工作正常！",
          at: Date.now(),
        }),
        keyB64,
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
    if (get().guestMode) return;

    const client = remoteManager.getClient(hostId);
    const isOnline = Boolean(client && client.getState().status === "online");
    if (!isOnline || !client) return;

    await ensureWasmReady();

    const host = get().hosts.find((h) => h.hostId === hostId);

    if (!get().webPushEnabled) {
      const plan = pushRegistrationTracker.planHost(hostId, undefined, true, Date.now());
      if (plan.action !== "unregister") return;

      pushRegistrationTracker.markInFlight(hostId, plan);
      try {
        await client.request({ op: "push_unregister" });
        clearPushRetryTimer(hostId);
        pushRegistrationTracker.recordSuccess(hostId, plan);
      } catch (err) {
        const retryDelayMs = pushRegistrationTracker.recordFailure(hostId, plan, Date.now());
        if (retryDelayMs !== null) {
          clearPushRetryTimer(hostId);
          const timer = setTimeout(() => {
            pushRetryTimers.delete(hostId);
            void get().syncWebPushForHost(hostId);
          }, retryDelayMs);
          pushRetryTimers.set(hostId, timer);
        }
        logDiagnostic("warn", "webpush", `Failed unregistering Web Push on ${hostId}: ${String(err)}`);
      }
      return;
    }

    if (!host?.relay?.url) return;

    const kinds = get().webPushKinds;
    const relayUrls = getRelayUrls(host.relay);

    try {
      const existingSub = await getExistingPushSubscription();
      if (existingSub) {
        const existingToken = serializePushSubscription(existingSub);
        const existingFp = computeWebPushFingerprint(existingToken, kinds, "production", relayUrls);
        const prePlan = pushRegistrationTracker.planHost(hostId, existingFp, true, Date.now());
        if (prePlan.action === "no_op") {
          return;
        }
      }

      const { subscription: sub, relayUrl: pushRelayUrl } =
        await ensureBrowserPushSubscriptionForRelay(host.relay);
      const tokenJson = serializePushSubscription(sub);
      const fingerprint = computeWebPushFingerprint(tokenJson, kinds, "production", relayUrls);
      const plan = pushRegistrationTracker.planHost(hostId, fingerprint, true, Date.now());

      if (plan.action !== "register") return;

      pushRegistrationTracker.markInFlight(hostId, plan);

      try {
        const keyBase64 = await getOrCreateHostPushKeyB64(hostId);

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

        clearPushRetryTimer(hostId);
        pushRegistrationTracker.recordSuccess(hostId, plan);

        logDiagnostic(
          "info",
          "webpush",
          `Registered Web Push on host ${host.hostName} (${pushRelayUrl})`,
        );
      } catch (rpcErr) {
        const retryDelayMs = pushRegistrationTracker.recordFailure(hostId, plan, Date.now());
        if (retryDelayMs !== null) {
          clearPushRetryTimer(hostId);
          const timer = setTimeout(() => {
            pushRetryTimers.delete(hostId);
            void get().syncWebPushForHost(hostId);
          }, retryDelayMs);
          pushRetryTimers.set(hostId, timer);
        }
        throw rpcErr;
      }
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

    const regEffects = stepCatalogSync({ kind: "register_host", hostId: record.hostId });
    void executeCatalogEffects(regEffects, set, get);

    set((s) => {
      const nextHosts = s.hosts.some((h) => h.hostId === record.hostId)
        ? s.hosts.map((h) => (h.hostId === record.hostId ? record : h))
        : [...s.hosts, record];
      return {
        hosts: nextHosts,
        mergedFeed: computeMergedFeed(nextHosts),
        pairingModalOpen: false,
        pendingPairUri: null,
        lnaPermission: lna,
      };
    });

    return record;
  },

  forgetHost: async (hostId) => {
    clearPushRetryTimer(hostId);
    pushRegistrationTracker.removeHost(hostId);
    const client = remoteManager.getClient(hostId);
    if (client && client.getState().status === "online") {
      await client.request({ op: "push_unregister" }).catch(() => undefined);
    }
    await deleteHostPushKey(hostId).catch(() => undefined);

    const remaining = await remoteManager.forgetHost(hostId);

    const clearSel = get().selectedChat?.hostId === hostId;
    if (clearSel) {
      cancelActiveChatRaf();
      resetChatSync();
    }

    const clearSubagent = get().subagentDrawer?.hostId === hostId;
    if (clearSubagent) {
      resetSubagentSync();
    }

    const clearBgTask = get().bgTaskDrawer?.hostId === hostId;
    if (clearBgTask) {
      resetBgTaskSync();
    }

    const forgetEffects = stepCatalogSync({ kind: "forget_host", hostId });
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
        mergedFeed: computeMergedFeed(remaining),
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

    set((s) => {
      const nextHosts = s.hosts.map((h) => (h.hostId === hostId ? updated : h));
      return {
        hosts: nextHosts,
        mergedFeed: computeMergedFeed(nextHosts),
      };
    });
  },

  updateHostEndpoints: async (hostId, update) => {
    const updated = await remoteManager.updateHostEndpoints(hostId, update);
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
    if (!client) return;

    const connState = client.getState();
    // Ensure catalog engine tracks current host state even if refreshHost is called directly in tests.
    if (readCatalogHostData(hostId) === null) {
      stepCatalogSync({ kind: "register_host", hostId });
      stepCatalogSync({ kind: "connection_state_changed", hostId, state: connState });
      clearHostFallbackTimer(hostId);
    }

    const effects = stepCatalogSync({ kind: "user_refresh_host", hostId });
    await executeCatalogEffects(effects, set, get);
  },

  updateProviderQuotas: async (hostId, quotas) => {
    const effects = stepCatalogSync({ kind: "update_provider_quotas", hostId, quotas });
    await executeCatalogEffects(effects, set, get);
  },

  loadMoreChats: async (hostId, limit = 50) => {
    const client = remoteManager.getClient(hostId);
    if (!client) return false;

    const existingChats = get().hostData[hostId]?.chats ?? [];
    const beforeUpdatedAtMs = existingChats.reduce<number | undefined>(
      (min, chat) => (min === undefined ? chat.updatedAtMs : Math.min(min, chat.updatedAtMs)),
      undefined,
    );

    const chats = await client.request<RemoteChatSummary[]>({
      op: "chat_list",
      beforeUpdatedAtMs,
      limit,
    });

    const list = Array.isArray(chats) ? chats : [];
    const hasMore = list.length >= limit;
    const effects = stepCatalogSync({
      kind: "append_chats_page",
      hostId,
      chats: list,
      hasMore,
    });
    await executeCatalogEffects(effects, set, get);
    return list.length > 0;
  },

  loadProviderModels: async (hostId, providerId) => {
    const existing = get().providerModelsByHost[hostId] ?? {};
    if (providerId && existing[providerId]) {
      return existing;
    }

    const client = remoteManager.getClient(hostId);
    if (!client) return existing;

    const payload = await client.request<RemoteProviderModelsPayload>({
      op: "provider_get_models",
      ...(providerId ? { providerId } : {}),
    });

    const merged = { ...existing, ...(payload?.models ?? {}) };
    set((s) => ({
      providerModelsByHost: {
        ...s.providerModelsByHost,
        [hostId]: merged,
      },
    }));

    return merged;
  },

  selectChat: async (hostId, chatId, isHibernatedHint) => {
    const summary = get().hostData[hostId]?.chats.find((c) => c.chatId === chatId);
    const isHibernated =
      isHibernatedHint ??
      summary?.isHibernated ??
      (catalogSyncEngine ? catalogSyncEngine.isChatHibernated(hostId, chatId) : false);
    const connState = getHostConnState(hostId, get());

    set({
      selectedChat: { hostId, chatId },
      chatRender: null,
      chatLoading: true,
      chatError: null,
      outlineDrawer: null,
    });

    const effects = stepChatSync({
      kind: "open",
      hostId,
      chatId,
      isHibernatedHint: isHibernated,
      connState,
    });

    await executeChatEffects(effects, set, get);
  },

  closeSelectedChat: () => {
    if (chatSyncEngine) {
      const effects = stepChatSync({ kind: "close" });
      void executeChatEffects(effects, set, get);
    }
    set({ selectedChat: null, chatRender: null, chatLoading: false, chatError: null });
  },

  reloadSelectedChat: async () => {
    const sel = get().selectedChat;
    if (!sel) return;

    const effects = stepChatSync({ kind: "user_reload" });
    await executeChatEffects(effects, set, get);
  },

  loadOlderChatPage: async () => {
    const effects = stepChatSync({ kind: "user_load_older" });
    await executeChatEffects(effects, set, get);
  },

  wakeHibernatedChat: async () => {
    const sel = get().selectedChat;
    if (!sel) return false;

    const effects = stepChatSync({ kind: "user_wake" });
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

    const upsertEffects = stepCatalogSync({ kind: "upsert_chat_summary", hostId, summary });
    await executeCatalogEffects(upsertEffects, set, get);
    await get().refreshHost(hostId);
    await get().selectChat(hostId, summary.chatId, false);
  },

  sendPrompt: async (text, attachments, references, intent) => {
    const sel = get().selectedChat;
    if (!sel) return;

    const effects = stepChatSync({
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

    const effects = stepCatalogSync({ kind: "user_refresh_feed", hostId });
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

    const effects = stepCatalogSync({ kind: "user_refresh_feed", hostId });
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

    const effects = stepCatalogSync({ kind: "user_refresh_feed", hostId });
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

    const effects = stepCatalogSync({ kind: "user_refresh_feed", hostId });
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
      const delEffects = stepCatalogSync({
        kind: "delete_chat_local",
        hostId: sel.hostId,
        chatId: sel.chatId,
      });
      await executeCatalogEffects(delEffects, set, get);
    } else if (
      (op === "chat_fork" || op === "chat_rename") &&
      res &&
      typeof res === "object" &&
      "chatId" in res &&
      "workspaceId" in res
    ) {
      const upsertEffects = stepCatalogSync({
        kind: "upsert_chat_summary",
        hostId: sel.hostId,
        summary: res as RemoteChatSummary,
      });
      await executeCatalogEffects(upsertEffects, set, get);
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

  openDiffModal: (title, diff, context) => {
    if (!diff.detailOmitted || !context?.itemId) {
      set({ diffModal: { title, diff, isLoading: false, error: null } });
      return;
    }

    set({ diffModal: { title, diff, isLoading: true, error: null } });

    const { hostId, chatId, itemId } = context;
    void (async () => {
      try {
        const client = remoteManager.getClient(hostId);
        if (!client) throw new Error("Host offline");

        const loadedDiff = await client.request<ToolDiff>({
          op: "chat_get_tool_diff",
          chatId,
          itemId,
          path: diff.path,
        });

        const sel = get().selectedChat;
        if (sel && sel.hostId === hostId && sel.chatId === chatId) {
          const effects = stepChatSync({
            kind: "apply_tool_diff",
            itemId,
            diff: loadedDiff,
          });
          await executeChatEffects(effects, set, get);
        }

        set((s) =>
          s.diffModal && s.diffModal.title === title
            ? { diffModal: { title, diff: loadedDiff, isLoading: false, error: null } }
            : {},
        );
      } catch (err) {
        set((s) =>
          s.diffModal && s.diffModal.title === title
            ? { diffModal: { ...s.diffModal, isLoading: false, error: String(err) } }
            : {},
        );
      }
    })();
  },

  closeDiffModal: () => set({ diffModal: null }),

  loadItemDetails: async (hostId, chatId, itemIds, fields, subagentId) => {
    if (itemIds.length === 0) return;
    const client = remoteManager.getClient(hostId);
    if (!client) return;

    try {
      const details = subagentId
        ? await client.request<RemoteTranscriptItemDetail[]>({
            op: "subagent_get_item_details",
            chatId,
            subagentId,
            itemIds,
            fields,
          })
        : await client.request<RemoteTranscriptItemDetail[]>({
            op: "chat_get_item_details",
            chatId,
            itemIds,
            fields,
          });

      if (!Array.isArray(details) || details.length === 0) return;

      if (subagentId) {
        const drawer = get().subagentDrawer;
        if (drawer && drawer.hostId === hostId && drawer.chatId === chatId) {
          const effects = stepSubagentSync({ kind: "apply_item_details", details });
          await executeSubagentEffects(effects, set, get);
        }
      } else {
        const sel = get().selectedChat;
        if (sel && sel.hostId === hostId && sel.chatId === chatId) {
          const effects = stepChatSync({ kind: "apply_item_details", details });
          await executeChatEffects(effects, set, get);
        }
      }
    } catch (err) {
      logDiagnostic("warn", "l2", `Failed loading item details for ${chatId}: ${String(err)}`);
    }
  },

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
    const effects = stepSubagentSync({
      kind: "open",
      hostId,
      chatId,
      subagentId,
      connState,
    });
    await executeSubagentEffects(effects, set, get);
  },

  loadOlderSubagentPage: async () => {
    const effects = stepSubagentSync({ kind: "user_load_older" });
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
    if (subagentSyncEngine) {
      const effects = stepSubagentSync({ kind: "close" });
      void executeSubagentEffects(effects, set, get);
    } else {
      activeSubagentTarget = null;
      set({ subagentDrawer: null });
    }
  },

  openBgTask: async (hostId, chatId, taskId) => {
    const connState = getHostConnState(hostId, get());
    const effects = stepBgTaskSync({
      kind: "open",
      hostId,
      chatId,
      taskId,
      connState,
    });
    await executeBgTaskEffects(effects, set);
  },

  refreshBgTask: async () => {
    const drawer = get().bgTaskDrawer;
    if (!drawer) return;

    const effects = stepBgTaskSync({ kind: "user_refresh" });
    await executeBgTaskEffects(effects, set);
  },

  loadEarlierBgTaskOutput: async () => {
    const drawer = get().bgTaskDrawer;
    const snap = drawer?.snapshot;
    if (!drawer || !snap?.hasEarlier) return;

    const client = remoteManager.getClient(drawer.hostId);
    if (!client) return;

    try {
      const page = await client.request<RemoteBackgroundTaskOutputPage>({
        op: "background_task_load_output",
        chatId: drawer.chatId,
        taskId: drawer.taskId,
        beforeByteOffset: snap.windowStartBytes ?? 0,
        maxBytes: 32_768,
      });
      const effects = stepBgTaskSync({ kind: "prepend_output_page", page });
      await executeBgTaskEffects(effects, set);
    } catch (err) {
      logDiagnostic("warn", "l2", `Failed loading earlier bgtask output: ${String(err)}`);
    }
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
    if (bgTaskSyncEngine) {
      const effects = stepBgTaskSync({ kind: "close" });
      void executeBgTaskEffects(effects, set);
    } else {
      activeBgTaskTarget = null;
      set({ bgTaskDrawer: null });
    }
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
    case "host_ready":
    case "host_delta": {
      clearHostFallbackTimer(hostId);
      const effects = stepCatalogSync({ kind: "incoming_event", hostId, event });
      void executeCatalogEffects(effects, set, get);
      break;
    }

    case "host_renamed": {
      set((s) => {
        const nextHosts = s.hosts.map((h) =>
          h.hostId === hostId ? { ...h, hostName: event.hostName } : h,
        );
        return {
          hosts: nextHosts,
          mergedFeed: computeMergedFeed(nextHosts),
        };
      });
      const effects = stepCatalogSync({ kind: "incoming_event", hostId, event });
      void executeCatalogEffects(effects, set, get);
      break;
    }

    case "workspaces_changed":
    case "providers_changed":
    case "provider_quotas":
    case "chat_deleted": {
      const effects = stepCatalogSync({ kind: "incoming_event", hostId, event });
      void executeCatalogEffects(effects, set, get);
      break;
    }

    case "chat_summary_changed": {
      const catalogEffects = stepCatalogSync({ kind: "incoming_event", hostId, event });
      void executeCatalogEffects(catalogEffects, set, get);

      const sel = get().selectedChat;
      if (sel && sel.hostId === hostId && sel.chatId === event.summary.chatId) {
        const chatEffects = stepChatSync({ kind: "incoming_event", event });
        void executeChatEffects(chatEffects, set, get);
      }
      break;
    }

    case "chat_snapshot":
    case "chat_delta": {
      const sel = get().selectedChat;
      if (sel && sel.hostId === hostId) {
        const effects = stepChatSync({ kind: "incoming_event", event });
        void executeChatEffects(effects, set, get);
      }
      break;
    }

    case "subagent_delta":
    case "subagent_summary_updated":
    case "subagent_rebound": {
      const drawer = get().subagentDrawer;
      if (drawer && drawer.hostId === hostId) {
        const effects = stepSubagentSync({ kind: "incoming_event", event });
        void executeSubagentEffects(effects, set, get);
      }
      break;
    }

    case "background_task_output": {
      const drawer = get().bgTaskDrawer;
      if (drawer && drawer.hostId === hostId) {
        const effects = stepBgTaskSync({ kind: "incoming_event", event });
        void executeBgTaskEffects(effects, set);
      }
      break;
    }

    default:
      break;
  }
}
