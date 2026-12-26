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

export type ThemeMode = "system" | "light" | "dark";
export type MainTab = "feed" | "hosts" | "settings";

export interface HostCache {
  workspaces: RemoteWorkspaceSummary[];
  providers: RemoteProviderSummary[];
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
  wakeHibernatedChat: () => Promise<void>;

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
    op: "chat_rename" | "chat_hibernate" | "chat_archive" | "chat_delete" | "chat_fork" | "chat_rewind",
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

// Active WASM replicas live outside Zustand state to prevent immer/serialization overhead.
let activeChatReplica: WasmChatReplica | null = null;
let activeChatHibernated = false;
let activeChatRaf: number | null = null;
let chatSelectionGeneration = 0;
let olderChatLoadInFlight: number | null = null;
let chatGapResyncInFlight: { generation: number; promise: Promise<void> } | null = null;

let activeSubagentReplica: WasmChatReplica | null = null;
let subagentGeneration = 0;
let olderSubagentLoadInFlight: number | null = null;
let subagentReattachInFlight: { generation: number; promise: Promise<void> } | null = null;

let nextLoadToken = 0;
let bgIdleDetachTimer: ReturnType<typeof setTimeout> | null = null;
let swMessageBound = false;
const notifiedNeedsYouIds = new Set<string>();

function readStorageItem(key: string): string | null {
  try {
    return typeof localStorage !== "undefined" ? localStorage.getItem(key) : null;
  } catch {
    return null;
  }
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

function isChatSelected(state: AppStoreState, hostId: string, chatId: string): boolean {
  return state.selectedChat?.hostId === hostId && state.selectedChat?.chatId === chatId;
}

function isSubagentDrawerOpen(
  state: AppStoreState,
  hostId: string,
  chatId: string,
  subagentId: string,
): boolean {
  const drawer = state.subagentDrawer;
  return (
    drawer !== null &&
    drawer.hostId === hostId &&
    drawer.chatId === chatId &&
    drawer.subagentId === subagentId
  );
}

function cancelActiveChatRaf(): void {
  if (activeChatRaf !== null) {
    if (typeof cancelAnimationFrame === "function") {
      cancelAnimationFrame(activeChatRaf);
    }
    activeChatRaf = null;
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

function scheduleChatRenderFlush(set: StoreSet): void {
  if (activeChatRaf !== null) return;

  const scheduledGeneration = chatSelectionGeneration;
  const scheduledReplica = activeChatReplica;

  activeChatRaf = requestAnimationFrame(() => {
    activeChatRaf = null;

    if (
      scheduledGeneration !== chatSelectionGeneration ||
      !activeChatReplica ||
      activeChatReplica !== scheduledReplica
    ) {
      return;
    }

    const json = activeChatReplica.renderPayloadJson(activeChatHibernated, false, undefined);
    const parsed = JSON.parse(json) as ChatRenderPayload;

    set(() => ({ chatRender: parsed, chatLoading: false, chatError: null }));
  });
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
      new Notification(`${item.hostName} · ${item.chat.customTitle || item.chat.title || "Agent"}`, {
        body:
          item.blocker?.kind === "permission"
            ? `Approval needed: ${item.blocker.title}`
            : item.blocker?.kind === "question"
              ? `Question: ${item.blocker.title}`
              : item.blocker?.kind === "artifact_review"
                ? `Review needed: ${item.blocker.title}`
                : "Agent needs your attention",
        tag: key,
      });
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

          if (nextState.status === "online") {
            void get().refreshHost(hostId);

            if (get().webPushEnabled && !get().guestMode) {
              void get().syncWebPushForHost(hostId);
            }

            // Re-attach active chat on reconnect or Relay -> LAN upgrade.
            const sel = get().selectedChat;
            if (sel && sel.hostId === hostId && !activeChatHibernated) {
              const rev = activeChatReplica ? activeChatReplica.revision() : undefined;
              void attachLiveChat(hostId, sel.chatId, rev, chatSelectionGeneration, set, get);
            }

            const drawer = get().subagentDrawer;
            if (drawer && drawer.hostId === hostId) {
              void triggerSubagentResync(
                drawer.hostId,
                drawer.chatId,
                drawer.subagentId,
                subagentGeneration,
                set,
                get,
              );
            }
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

    // Hydrate cached host data immediately for 0ms cold-start UI rendering.
    const cachedData: Record<string, HostCache> = {};

    for (const host of init.hosts) {
      const cached = await loadCachedHostData(host.hostId);
      if (cached) {
        cachedData[host.hostId] = {
          workspaces: cached.info.workspaces,
          providers: cached.info.providers,
          chats: cached.info.chats.filter(isRemoteVisibleChat),
          feed: cached.feed.filter(isRemoteVisibleFeedEntry),
        };
      }
    }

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
      hostData: cachedData,
      lnaPermission: lna,
      webPushEnabled: activeWebPush,
      pairingModalOpen: Boolean(hashPair),
      pendingPairUri: hashPair,
    });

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
          const sel = get().selectedChat;
          const phase = get().chatRender?.slots.phase;

          if (sel && phase && phase !== "prompting" && phase !== "awaiting_permission") {
            const client = remoteManager.getClient(sel.hostId);
            void client?.request({ op: "chat_detach", chatId: sel.chatId }).catch(() => undefined);
          }
        }, 5 * 60 * 1000);
      } else {
        if (bgIdleDetachTimer) {
          clearTimeout(bgIdleDetachTimer);
          bgIdleDetachTimer = null;
        }

        const sel = get().selectedChat;
        if (sel && !activeChatHibernated && get().hostStates[sel.hostId]?.status === "online") {
          const rev = activeChatReplica ? activeChatReplica.revision() : undefined;
          void attachLiveChat(sel.hostId, sel.chatId, rev, chatSelectionGeneration, set, get);
        }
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
    chatSelectionGeneration += 1;
    olderChatLoadInFlight = null;
    chatGapResyncInFlight = null;
    cancelActiveChatRaf();
    activeChatReplica?.free();
    activeChatReplica = null;

    subagentGeneration += 1;
    olderSubagentLoadInFlight = null;
    subagentReattachInFlight = null;
    activeSubagentReplica?.free();
    activeSubagentReplica = null;

    set({
      initialized: false,
      guestMode: enabled,
      hosts: [],
      hostStates: {},
      hostData: {},
      selectedChat: null,
      chatRender: null,
      subagentDrawer: null,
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
          logDiagnostic("info", "webpush", `Registered Web Push on host ${host.hostName} (${pushRelayUrl})`);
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

      // Re-sync desktop push_register if this host is currently online.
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

      logDiagnostic("info", "webpush", `Registered Web Push on host ${host.hostName} (${pushRelayUrl})`);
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

    set((s) => {
      const nextStates = { ...s.hostStates };
      const nextData = { ...s.hostData };
      delete nextStates[hostId];
      delete nextData[hostId];

      const clearSel = s.selectedChat?.hostId === hostId;
      if (clearSel) {
        chatSelectionGeneration += 1;
        olderChatLoadInFlight = null;
        chatGapResyncInFlight = null;
        cancelActiveChatRaf();
        activeChatReplica?.free();
        activeChatReplica = null;
      }

      const clearSubagent = s.subagentDrawer?.hostId === hostId;
      if (clearSubagent) {
        subagentGeneration += 1;
        olderSubagentLoadInFlight = null;
        subagentReattachInFlight = null;
        activeSubagentReplica?.free();
        activeSubagentReplica = null;
      }

      return {
        hosts: remaining,
        hostStates: nextStates,
        hostData: nextData,
        selectedChat: clearSel ? null : s.selectedChat,
        chatRender: clearSel ? null : s.chatRender,
        subagentDrawer: clearSubagent ? null : s.subagentDrawer,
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

    try {
      const [info, feed] = await Promise.all([
        client.request<RemoteHostInfo>({ op: "host_info" }),
        client.request<RemoteFeedEntry[]>({ op: "feed_snapshot" }),
      ]);

      const visibleChats = info.chats.filter(isRemoteVisibleChat);
      const visibleFeed = feed.filter(isRemoteVisibleFeedEntry);

      set((s) => ({
        hostData: {
          ...s.hostData,
          [hostId]: {
            workspaces: info.workspaces,
            providers: info.providers,
            chats: visibleChats,
            feed: visibleFeed,
          },
        },
      }));

      void saveCachedHostData(hostId, { ...info, chats: visibleChats }, visibleFeed);
      updateDocumentBadgeAndNotify(get());
    } catch (err) {
      logDiagnostic("warn", "refresh", `Failed refreshing host ${hostId}: ${String(err)}`);
    }
  },

  selectChat: async (hostId, chatId, isHibernatedHint) => {
    const prev = get().selectedChat;

    if (prev && (prev.hostId !== hostId || prev.chatId !== chatId)) {
      const prevClient = remoteManager.getClient(prev.hostId);
      void prevClient?.request({ op: "chat_detach", chatId: prev.chatId }).catch(() => undefined);
    }

    const generation = ++chatSelectionGeneration;
    olderChatLoadInFlight = null;
    chatGapResyncInFlight = null;
    cancelActiveChatRaf();
    activeChatReplica?.free();
    activeChatReplica = null;

    const summary = get().hostData[hostId]?.chats.find((c) => c.chatId === chatId);
    const isHibernated = isHibernatedHint ?? summary?.isHibernated ?? false;
    activeChatHibernated = isHibernated;

    set({
      selectedChat: { hostId, chatId },
      chatRender: null,
      chatLoading: true,
      chatError: null,
      outlineDrawer: null,
    });

    // Hydrate cached chat snapshot for instant 0ms paint while live attach runs.
    await ensureWasmReady();
    const cached = await loadCachedChatSnapshot(hostId, chatId);

    if (generation !== chatSelectionGeneration || !isChatSelected(get(), hostId, chatId)) {
      return;
    }

    let cachedRevision: number | undefined;

    if (cached) {
      try {
        activeChatReplica = WasmChatReplica.fromSnapshotJson(cached.snapshotJson);
        cachedRevision = cached.revision;
        const parsed = JSON.parse(
          activeChatReplica.renderPayloadJson(isHibernated, true, undefined),
        ) as ChatRenderPayload;
        set({ chatRender: parsed });
      } catch {
        activeChatReplica = null;
      }
    }

    const client = remoteManager.getClient(hostId);
    if (!client || client.getState().status !== "online") {
      if (generation === chatSelectionGeneration && isChatSelected(get(), hostId, chatId)) {
        set({ chatLoading: false });
      }
      return;
    }

    if (isHibernated) {
      try {
        const snap = await client.request<Record<string, unknown>>({
          op: "chat_get_cached_view",
          chatId,
          pageSize: 80,
        });

        if (generation !== chatSelectionGeneration || !isChatSelected(get(), hostId, chatId)) {
          return;
        }

        const snapJson = JSON.stringify(snap);
        cancelActiveChatRaf();
        activeChatReplica?.free();
        activeChatReplica = WasmChatReplica.fromSnapshotJson(snapJson);
        const parsed = JSON.parse(
          activeChatReplica.renderPayloadJson(true, false, undefined),
        ) as ChatRenderPayload;

        set({ chatRender: parsed, chatLoading: false, chatError: null });
        void saveCachedChatSnapshot(hostId, chatId, snapJson, activeChatReplica.revision());
      } catch (err) {
        if (generation === chatSelectionGeneration && isChatSelected(get(), hostId, chatId)) {
          set({ chatLoading: false, chatError: String(err) });
        }
      }

      return;
    }

    await attachLiveChat(hostId, chatId, cachedRevision, generation, set, get);

    if (generation === chatSelectionGeneration && isChatSelected(get(), hostId, chatId)) {
      void client.request({ op: "chat_mark_read", chatId }).catch(() => undefined);
    }
  },

  closeSelectedChat: () => {
    const prev = get().selectedChat;

    if (prev) {
      const client = remoteManager.getClient(prev.hostId);
      void client?.request({ op: "chat_detach", chatId: prev.chatId }).catch(() => undefined);
    }

    chatSelectionGeneration += 1;
    olderChatLoadInFlight = null;
    chatGapResyncInFlight = null;
    cancelActiveChatRaf();
    activeChatReplica?.free();
    activeChatReplica = null;
    set({ selectedChat: null, chatRender: null, chatLoading: false, chatError: null });
  },

  loadOlderChatPage: async () => {
    const sel = get().selectedChat;
    const replica = activeChatReplica;
    if (!sel || !replica || !replica.hasOlderItems() || olderChatLoadInFlight !== null) {
      return;
    }

    const client = remoteManager.getClient(sel.hostId);
    if (!client) return;

    const { hostId, chatId } = sel;
    const generation = chatSelectionGeneration;
    const requestEpoch = replicaEpoch(replica);
    const expectedBeforeSeq = replica.startIndex();
    const token = ++nextLoadToken;
    olderChatLoadInFlight = token;

    try {
      const page = await client.request<Record<string, unknown>>({
        op: "chat_load_page",
        chatId,
        beforeIndex: expectedBeforeSeq,
        pageSize: 80,
      });

      if (
        generation !== chatSelectionGeneration ||
        !isChatSelected(get(), hostId, chatId) ||
        activeChatReplica !== replica
      ) {
        return;
      }

      const outcome = prependOlderPageChecked(
        replica,
        JSON.stringify(page),
        requestEpoch,
        expectedBeforeSeq,
      );

      if (outcome === "prepended" || outcome === "reached_start") {
        const parsed = JSON.parse(
          replica.renderPayloadJson(activeChatHibernated, false, undefined),
        ) as ChatRenderPayload;
        set({ chatRender: parsed });
      }
    } catch (err) {
      if (generation === chatSelectionGeneration && isChatSelected(get(), hostId, chatId)) {
        get().showToast("error", String(err));
      }
    } finally {
      if (olderChatLoadInFlight === token) {
        olderChatLoadInFlight = null;
      }
    }
  },

  wakeHibernatedChat: async () => {
    const sel = get().selectedChat;
    if (!sel) return;

    const client = remoteManager.getClient(sel.hostId);
    if (!client) return;

    const { hostId, chatId } = sel;
    const generation = chatSelectionGeneration;
    set({ chatLoading: true, chatError: null });

    try {
      await client.request({ op: "chat_load", chatId });
      if (generation !== chatSelectionGeneration || !isChatSelected(get(), hostId, chatId)) {
        return;
      }

      activeChatHibernated = false;
      await attachLiveChat(hostId, chatId, undefined, generation, set, get);
      void get().refreshHost(hostId);
    } catch (err) {
      if (generation === chatSelectionGeneration && isChatSelected(get(), hostId, chatId)) {
        set({ chatLoading: false, chatError: String(err) });
      }
    }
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

    const client = remoteManager.getClient(sel.hostId);
    if (!client) throw new Error("Host is offline");

    if (activeChatHibernated) {
      await get().wakeHibernatedChat();
    }

    await client.request({
      op: "prompt_submit",
      chatId: sel.chatId,
      text,
      attachments,
      references,
      intent,
    });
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

    void get().refreshHost(hostId);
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

    void get().refreshHost(hostId);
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

    void get().refreshHost(hostId);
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

    void get().refreshHost(hostId);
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
    const prev = get().subagentDrawer;
    if (
      prev &&
      (prev.hostId !== hostId || prev.chatId !== chatId || prev.subagentId !== subagentId)
    ) {
      const prevClient = remoteManager.getClient(prev.hostId);
      void prevClient
        ?.request({
          op: "subagent_detach",
          chatId: prev.chatId,
          subagentId: prev.subagentId,
        })
        .catch(() => undefined);
    }

    const generation = ++subagentGeneration;
    olderSubagentLoadInFlight = null;
    subagentReattachInFlight = null;
    activeSubagentReplica?.free();
    activeSubagentReplica = null;

    set({
      subagentDrawer: {
        hostId,
        chatId,
        subagentId,
        summary: null,
        rowsJson: null,
        hasOlder: false,
        isLoading: true,
        error: null,
      },
    });

    await attachSubagentStream(hostId, chatId, subagentId, generation, true, set, get);
  },

  loadOlderSubagentPage: async () => {
    const drawer = get().subagentDrawer;
    const replica = activeSubagentReplica;
    if (!drawer || !replica || !replica.hasOlderItems() || olderSubagentLoadInFlight !== null) {
      return;
    }

    const client = remoteManager.getClient(drawer.hostId);
    if (!client) return;

    const { hostId, chatId, subagentId } = drawer;
    const generation = subagentGeneration;
    const requestEpoch = replicaEpoch(replica);
    const expectedBeforeSeq = replica.startIndex();
    const token = ++nextLoadToken;
    olderSubagentLoadInFlight = token;

    try {
      const page = await client.request<Record<string, unknown>>({
        op: "subagent_load_page",
        chatId,
        subagentId,
        beforeIndex: expectedBeforeSeq,
        pageSize: 80,
      });

      if (
        generation !== subagentGeneration ||
        !isSubagentDrawerOpen(get(), hostId, chatId, subagentId) ||
        activeSubagentReplica !== replica
      ) {
        return;
      }

      const outcome = prependOlderPageChecked(
        replica,
        JSON.stringify(page),
        requestEpoch,
        expectedBeforeSeq,
      );

      if (outcome === "prepended" || outcome === "reached_start") {
        const rowsJson = replica.renderSubagentRowsJson();
        const hasOlder = replica.hasOlderItems();

        set((s) => ({
          subagentDrawer: s.subagentDrawer
            ? { ...s.subagentDrawer, rowsJson, hasOlder }
            : null,
        }));
      }
    } catch (err) {
      if (
        generation === subagentGeneration &&
        isSubagentDrawerOpen(get(), hostId, chatId, subagentId)
      ) {
        get().showToast("error", String(err));
      }
    } finally {
      if (olderSubagentLoadInFlight === token) {
        olderSubagentLoadInFlight = null;
      }
    }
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
    const drawer = get().subagentDrawer;
    if (drawer) {
      const client = remoteManager.getClient(drawer.hostId);
      void client
        ?.request({
          op: "subagent_detach",
          chatId: drawer.chatId,
          subagentId: drawer.subagentId,
        })
        .catch(() => undefined);
    }

    subagentGeneration += 1;
    olderSubagentLoadInFlight = null;
    subagentReattachInFlight = null;
    activeSubagentReplica?.free();
    activeSubagentReplica = null;
    set({ subagentDrawer: null });
  },

  openBgTask: async (hostId, chatId, taskId) => {
    set({
      bgTaskDrawer: {
        hostId,
        chatId,
        taskId,
        snapshot: null,
        isLoading: true,
        error: null,
      },
    });

    try {
      const client = remoteManager.getClient(hostId);
      if (!client) throw new Error("Host offline");

      const snapshot = await client.request<BackgroundTaskOutputSnapshot>({
        op: "background_task_attach",
        chatId,
        taskId,
      });

      set({
        bgTaskDrawer: { hostId, chatId, taskId, snapshot, isLoading: false, error: null },
      });
    } catch (err) {
      set((s) => ({
        bgTaskDrawer: s.bgTaskDrawer
          ? { ...s.bgTaskDrawer, isLoading: false, error: String(err) }
          : null,
      }));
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
    const drawer = get().bgTaskDrawer;
    if (drawer) {
      const client = remoteManager.getClient(drawer.hostId);
      void client
        ?.request({
          op: "background_task_detach",
          chatId: drawer.chatId,
          taskId: drawer.taskId,
        })
        .catch(() => undefined);
    }

    set({ bgTaskDrawer: null });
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

async function attachLiveChat(
  hostId: string,
  chatId: string,
  sinceRevision: number | undefined,
  expectedGeneration: number,
  set: StoreSet,
  get: StoreGet,
): Promise<void> {
  if (expectedGeneration !== chatSelectionGeneration || !isChatSelected(get(), hostId, chatId)) {
    return;
  }

  const client = remoteManager.getClient(hostId);
  if (!client || client.getState().status !== "online") return;

  const replicaAtStart = activeChatReplica;
  const epochAtStart = replicaAtStart ? replicaEpoch(replicaAtStart) : -1;

  try {
    const res = await client.request<RemoteAttachResult>({
      op: "chat_attach",
      chatId,
      sinceRevision,
      pageSize: 80,
    });

    if (expectedGeneration !== chatSelectionGeneration || !isChatSelected(get(), hostId, chatId)) {
      return;
    }

    await ensureWasmReady();

    if (expectedGeneration !== chatSelectionGeneration || !isChatSelected(get(), hostId, chatId)) {
      return;
    }

    if (res.mode === "snapshot") {
      const snapJson = JSON.stringify(res.snapshot);
      cancelActiveChatRaf();
      activeChatReplica?.free();
      activeChatReplica = WasmChatReplica.fromSnapshotJson(snapJson);
      activeChatHibernated = false;
      const parsed = JSON.parse(
        activeChatReplica.renderPayloadJson(false, false, undefined),
      ) as ChatRenderPayload;

      set(() => ({ chatRender: parsed, chatLoading: false, chatError: null }));
      void saveCachedChatSnapshot(hostId, chatId, snapJson, activeChatReplica.revision());
    } else if (res.mode === "catchup") {
      let gap =
        !activeChatReplica ||
        activeChatReplica !== replicaAtStart ||
        replicaEpoch(activeChatReplica) !== epochAtStart;

      if (!gap && activeChatReplica) {
        for (const patch of res.patches) {
          const outcome = activeChatReplica.applyPatchJson(JSON.stringify(patch));
          if (outcome === "gap") {
            gap = true;
            break;
          }
        }
      }

      if (gap) {
        await attachLiveChat(hostId, chatId, undefined, expectedGeneration, set, get);
        return;
      }

      if (activeChatReplica) {
        const parsed = JSON.parse(
          activeChatReplica.renderPayloadJson(false, false, undefined),
        ) as ChatRenderPayload;
        set(() => ({ chatRender: parsed, chatLoading: false, chatError: null }));
        void saveCachedChatSnapshot(
          hostId,
          chatId,
          activeChatReplica.snapshotJson(),
          activeChatReplica.revision(),
        );
      }
    }
  } catch (err) {
    if (expectedGeneration === chatSelectionGeneration && isChatSelected(get(), hostId, chatId)) {
      set(() => ({ chatLoading: false, chatError: String(err) }));
    }
  }
}

function triggerChatGapResync(
  hostId: string,
  chatId: string,
  generation: number,
  set: StoreSet,
  get: StoreGet,
): Promise<void> {
  if (chatGapResyncInFlight && chatGapResyncInFlight.generation === generation) {
    return chatGapResyncInFlight.promise;
  }

  const promise = attachLiveChat(hostId, chatId, undefined, generation, set, get).finally(() => {
    if (chatGapResyncInFlight?.promise === promise) {
      chatGapResyncInFlight = null;
    }
  });

  chatGapResyncInFlight = { generation, promise };
  return promise;
}

async function attachSubagentStream(
  hostId: string,
  chatId: string,
  subagentId: string,
  expectedGeneration: number,
  recordError: boolean,
  set: StoreSet,
  get: StoreGet,
): Promise<void> {
  if (expectedGeneration !== subagentGeneration) return;

  try {
    const client = remoteManager.getClient(hostId);
    if (!client) throw new Error("Host offline");

    const snap = await client.request<{
      subagentId: string;
      summary: SubagentSummary;
      view: Record<string, unknown>;
    }>({
      op: "subagent_attach",
      chatId,
      subagentId,
      pageSize: 80,
    });

    await ensureWasmReady();

    const drawer = get().subagentDrawer;
    if (
      expectedGeneration !== subagentGeneration ||
      !drawer ||
      drawer.hostId !== hostId ||
      drawer.chatId !== chatId ||
      (drawer.subagentId !== subagentId && drawer.subagentId !== snap.subagentId)
    ) {
      return;
    }

    activeSubagentReplica?.free();
    activeSubagentReplica = createSubagentReplica(snap.subagentId, JSON.stringify(snap.view));
    const rowsJson = activeSubagentReplica.renderSubagentRowsJson();

    set(() => ({
      subagentDrawer: {
        hostId,
        chatId,
        subagentId: snap.subagentId,
        summary: snap.summary,
        rowsJson,
        hasOlder: activeSubagentReplica ? activeSubagentReplica.hasOlderItems() : false,
        isLoading: false,
        error: null,
      },
    }));
  } catch (err) {
    if (recordError && expectedGeneration === subagentGeneration) {
      set((s) => ({
        subagentDrawer: s.subagentDrawer
          ? { ...s.subagentDrawer, isLoading: false, error: String(err) }
          : null,
      }));
    }
  }
}

function triggerSubagentResync(
  hostId: string,
  chatId: string,
  subagentId: string,
  generation: number,
  set: StoreSet,
  get: StoreGet,
): Promise<void> {
  if (subagentReattachInFlight && subagentReattachInFlight.generation === generation) {
    return subagentReattachInFlight.promise;
  }

  const promise = attachSubagentStream(
    hostId,
    chatId,
    subagentId,
    generation,
    false,
    set,
    get,
  ).finally(() => {
    if (subagentReattachInFlight?.promise === promise) {
      subagentReattachInFlight = null;
    }
  });

  subagentReattachInFlight = { generation, promise };
  return promise;
}

function handleRemoteEvent(
  hostId: string,
  event: RemoteEvent,
  set: (fn: (s: AppStoreState) => Partial<AppStoreState>) => void,
  get: () => AppStoreState,
): void {
  switch (event.type) {
    case "host_ready": {
      set((s) => ({
        hostData: {
          ...s.hostData,
          [hostId]: {
            workspaces: event.info.workspaces,
            providers: event.info.providers,
            chats: event.info.chats.filter(isRemoteVisibleChat),
            feed: s.hostData[hostId]?.feed ?? [],
          },
        },
      }));
      void get().refreshHost(hostId);
      break;
    }

    case "workspaces_changed": {
      set((s) => {
        const prev = s.hostData[hostId] ?? { workspaces: [], providers: [], chats: [], feed: [] };
        return {
          hostData: { ...s.hostData, [hostId]: { ...prev, workspaces: event.workspaces } },
        };
      });
      break;
    }

    case "providers_changed": {
      set((s) => {
        const prev = s.hostData[hostId] ?? { workspaces: [], providers: [], chats: [], feed: [] };
        return {
          hostData: { ...s.hostData, [hostId]: { ...prev, providers: event.providers } },
        };
      });
      break;
    }

    case "chat_summary_changed": {
      set((s) => {
        const prev = s.hostData[hostId] ?? { workspaces: [], providers: [], chats: [], feed: [] };

        if (!isRemoteVisibleChat(event.summary)) {
          const chats = prev.chats.filter((c) => c.chatId !== event.summary.chatId);
          const feed = prev.feed.filter((f) => f.chat.chatId !== event.summary.chatId);

          return {
            hostData: { ...s.hostData, [hostId]: { ...prev, chats, feed } },
          };
        }

        const exists = prev.chats.some((c) => c.chatId === event.summary.chatId);
        const chats = exists
          ? prev.chats.map((c) => (c.chatId === event.summary.chatId ? event.summary : c))
          : [event.summary, ...prev.chats];

        return {
          hostData: { ...s.hostData, [hostId]: { ...prev, chats } },
        };
      });

      if (event.summary.chatType !== "side") {
        void get().refreshHost(hostId);
      }
      break;
    }

    case "chat_deleted": {
      set((s) => {
        const prev = s.hostData[hostId];
        if (!prev) return {};
        return {
          hostData: {
            ...s.hostData,
            [hostId]: {
              ...prev,
              chats: prev.chats.filter((c) => c.chatId !== event.chatId),
              feed: prev.feed.filter((f) => f.chat.chatId !== event.chatId),
            },
          },
        };
      });
      break;
    }

    case "chat_snapshot": {
      const sel = get().selectedChat;
      const snapChatId = String(event.snapshot.sessionId ?? "");

      if (sel && sel.hostId === hostId && sel.chatId === snapChatId) {
        const snapJson = JSON.stringify(event.snapshot);
        cancelActiveChatRaf();
        activeChatReplica?.free();
        activeChatReplica = WasmChatReplica.fromSnapshotJson(snapJson);
        activeChatHibernated = false;
        scheduleChatRenderFlush(set);
        void saveCachedChatSnapshot(hostId, snapChatId, snapJson, activeChatReplica.revision());
      }
      break;
    }

    case "chat_patch": {
      const sel = get().selectedChat;
      const patchChatId = String(event.patch.sessionId ?? "");

      if (sel && sel.hostId === hostId && sel.chatId === patchChatId && activeChatReplica) {
        const outcome = activeChatReplica.applyPatchJson(JSON.stringify(event.patch));

        if (outcome === "gap") {
          void triggerChatGapResync(hostId, patchChatId, chatSelectionGeneration, set, get);
        } else if (outcome === "applied") {
          scheduleChatRenderFlush(set);
        }
      }
      break;
    }

    case "subagent_patch": {
      const drawer = get().subagentDrawer;
      if (
        drawer &&
        drawer.hostId === hostId &&
        drawer.chatId === event.chatId &&
        drawer.subagentId === event.subagentId &&
        activeSubagentReplica
      ) {
        const outcome = activeSubagentReplica.applyPatchJson(JSON.stringify(event.patch));
        if (outcome === "applied") {
          const rowsJson = activeSubagentReplica.renderSubagentRowsJson();
          const hasOlder = activeSubagentReplica.hasOlderItems();
          set((s) => ({
            subagentDrawer: s.subagentDrawer
              ? { ...s.subagentDrawer, rowsJson, hasOlder }
              : null,
          }));
        } else if (outcome === "gap") {
          void triggerSubagentResync(
            drawer.hostId,
            drawer.chatId,
            drawer.subagentId,
            subagentGeneration,
            set,
            get,
          );
        }
      }
      break;
    }

    case "subagent_summary_updated": {
      const drawer = get().subagentDrawer;
      if (
        drawer &&
        drawer.hostId === hostId &&
        drawer.chatId === event.chatId &&
        drawer.subagentId === event.summary.subagentId
      ) {
        set((s) => ({
          subagentDrawer: s.subagentDrawer
            ? { ...s.subagentDrawer, summary: event.summary }
            : null,
        }));
      }
      break;
    }

    case "subagent_rebound": {
      const drawer = get().subagentDrawer;
      if (
        drawer &&
        drawer.hostId === hostId &&
        drawer.chatId === event.chatId &&
        drawer.subagentId === event.oldId
      ) {
        if (activeSubagentReplica) {
          rebindSubagentReplica(activeSubagentReplica, event.oldId, event.newId);
        }
        set((s) => ({
          subagentDrawer: s.subagentDrawer
            ? { ...s.subagentDrawer, subagentId: event.newId }
            : null,
        }));
      }
      break;
    }

    case "background_task_output": {
      const drawer = get().bgTaskDrawer;
      if (
        drawer &&
        drawer.hostId === hostId &&
        drawer.chatId === event.chatId &&
        drawer.taskId === event.delta.taskId &&
        drawer.snapshot
      ) {
        const existing = drawer.snapshot;
        const nextSnap: BackgroundTaskOutputSnapshot = {
          ...existing,
          summary: event.delta.summary ?? existing.summary,
          chunks: event.delta.replace
            ? event.delta.chunks
            : [...existing.chunks, ...event.delta.chunks],
          truncated: event.delta.truncated ?? existing.truncated,
          streaming: event.delta.streaming ?? existing.streaming,
        };

        set((s) => ({
          bgTaskDrawer: s.bgTaskDrawer ? { ...s.bgTaskDrawer, snapshot: nextSnap } : null,
        }));
      }
      break;
    }

    default:
      break;
  }
}
