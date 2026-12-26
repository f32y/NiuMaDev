import { beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import type { RemoteEvent } from "../protocol/types";
import type { HostConnectionState } from "../transport/types";

type Deferred<T> = {
  promise: Promise<T>;
  resolve: (value: T) => void;
  reject: (reason?: unknown) => void;
};

function createDeferred<T>(): Deferred<T> {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

interface SnapshotCursor {
  revision: number;
  startIndex: number;
  endIndex: number;
  totalItems: number;
}

interface SnapshotData {
  sessionId: string;
  cursor: SnapshotCursor;
  items: Array<{ kind: string; id: string; turn: number; text: string; createdAtMs: number }>;
  slots: {
    title: string;
    phase: string;
    configOptions: unknown[];
    commands: unknown[];
    plan: unknown[];
    pendingPermissions: unknown[];
  };
}

interface PatchData {
  sessionId: string;
  fromRevision: number;
  toRevision: number;
  ops: Array<Record<string, unknown>>;
}

class FakeWasmChatReplica {
  static subagentInitCalls: Array<{ subagentId: string; chatId: string }> = [];
  static created: FakeWasmChatReplica[] = [];

  private snap: SnapshotData;
  private currentEpoch = 0;
  private subagentId: string | null;
  freed = false;
  rebindCalls: Array<{ from: string; to: string }> = [];

  constructor(snap: SnapshotData, subagentId: string | null) {
    this.snap = structuredClone(snap);
    this.subagentId = subagentId;
    FakeWasmChatReplica.created.push(this);
  }

  static fromSnapshotJson(json: string): FakeWasmChatReplica {
    return new FakeWasmChatReplica(JSON.parse(json) as SnapshotData, null);
  }

  static fromSubagentSnapshotJson(subagentId: string, json: string): FakeWasmChatReplica {
    const parsed = JSON.parse(json) as SnapshotData;
    FakeWasmChatReplica.subagentInitCalls.push({
      subagentId,
      chatId: parsed.sessionId,
    });
    return new FakeWasmChatReplica(parsed, subagentId);
  }

  free(): void {
    this.freed = true;
  }

  revision(): number {
    return this.snap.cursor.revision;
  }

  epoch(): number {
    return this.currentEpoch;
  }

  bumpEpochForTest(): void {
    this.currentEpoch += 1;
  }

  startIndex(): number {
    return this.snap.cursor.startIndex;
  }

  hasOlderItems(): boolean {
    return this.snap.cursor.startIndex > 0;
  }

  rebindSubagent(from: string, to: string): boolean {
    this.rebindCalls.push({ from, to });
    if (this.subagentId !== from || this.subagentId === to) {
      return false;
    }
    this.subagentId = to;
    this.currentEpoch += 1;
    return true;
  }

  applyPatchJson(patchJson: string): string {
    const patch = JSON.parse(patchJson) as PatchData;
    if (patch.sessionId !== this.snap.sessionId) {
      return "stale";
    }
    if (patch.toRevision <= this.snap.cursor.revision) {
      return "stale";
    }
    if (patch.fromRevision !== this.snap.cursor.revision) {
      return "gap";
    }
    this.snap.cursor.revision = patch.toRevision;
    return "applied";
  }

  prependOlderPageCheckedJson(
    pageJson: string,
    requestEpoch: number,
    expectedBeforeSeq: number,
  ): string {
    const page = JSON.parse(pageJson) as SnapshotData;
    if (page.sessionId !== this.snap.sessionId) return "rejected";
    if (requestEpoch !== this.currentEpoch) return "rejected";
    if (expectedBeforeSeq !== this.snap.cursor.startIndex) return "rejected";

    if (page.items.length === 0) {
      if (page.cursor.startIndex > 0) return "rejected";
      this.snap.cursor.startIndex = 0;
      return "reached_start";
    }

    if (page.cursor.startIndex >= this.snap.cursor.startIndex) return "rejected";
    if (page.cursor.startIndex + page.items.length < this.snap.cursor.startIndex) {
      return "rejected";
    }

    const keepCount = this.snap.cursor.startIndex - page.cursor.startIndex;
    this.snap.items = [...page.items.slice(0, keepCount), ...this.snap.items];
    this.snap.cursor.startIndex = page.cursor.startIndex;
    this.snap.cursor.endIndex = this.snap.cursor.startIndex + this.snap.items.length;
    this.snap.cursor.totalItems = Math.max(
      this.snap.cursor.totalItems,
      page.cursor.totalItems,
      this.snap.cursor.endIndex,
    );

    return "prepended";
  }

  prependOlderPageJson(pageJson: string): boolean {
    return (
      this.prependOlderPageCheckedJson(pageJson, this.currentEpoch, this.snap.cursor.startIndex) ===
      "prepended"
    );
  }

  snapshotJson(): string {
    return JSON.stringify(this.snap);
  }

  renderPayloadJson(
    isHibernatedPreview: boolean,
    isLoading: boolean,
    errorMessage?: string | null,
  ): string {
    return JSON.stringify({
      chatId: this.snap.sessionId,
      revision: this.snap.cursor.revision,
      startIndex: this.snap.cursor.startIndex,
      endIndex: this.snap.cursor.endIndex,
      totalItems: this.snap.cursor.totalItems,
      hasOlder: this.hasOlderItems(),
      isHibernatedPreview,
      isLoading,
      errorMessage: errorMessage ?? null,
      slots: this.snap.slots,
      rows: this.snap.items.map((item) => ({ kind: "assistant", item })),
    });
  }

  renderSubagentRowsJson(): string {
    return JSON.stringify({
      revision: this.snap.cursor.revision,
      startIndex: this.snap.cursor.startIndex,
      endIndex: this.snap.cursor.endIndex,
      totalItems: this.snap.cursor.totalItems,
      hasOlder: this.hasOlderItems(),
      rows: this.snap.items.map((item) => ({ kind: "assistant", item })),
    });
  }
}

function makeSnapshot(
  chatId: string,
  revision: number,
  startIndex: number,
  itemIds: string[],
  totalItems = startIndex + itemIds.length,
): SnapshotData {
  return {
    sessionId: chatId,
    cursor: {
      revision,
      startIndex,
      endIndex: startIndex + itemIds.length,
      totalItems,
    },
    items: itemIds.map((id, idx) => ({
      kind: "assistant_message",
      id,
      turn: idx + 1,
      text: `msg-${id}`,
      createdAtMs: 1_700_000_000_000 + idx,
    })),
    slots: {
      title: `Title ${chatId}`,
      phase: "ready",
      configOptions: [],
      commands: [],
      plan: [],
      pendingPermissions: [],
    },
  };
}

function makeSubagentSummary(subagentId: string, label = "Worker") {
  return {
    subagentId,
    turn: 1,
    label,
    status: "running" as const,
    startedAtMs: 1_700_000_000_000,
    isBackground: false,
    canStop: true,
    hasTranscript: true,
  };
}

function installBrowserStubs(): void {
  const storage = new Map<string, string>();
  const mockLocalStorage = {
    getItem: (key: string) => storage.get(key) ?? null,
    setItem: (key: string, value: string) => {
      storage.set(key, value);
    },
    removeItem: (key: string) => {
      storage.delete(key);
    },
    clear: () => {
      storage.clear();
    },
  };

  Object.defineProperty(globalThis, "localStorage", {
    value: mockLocalStorage,
    configurable: true,
    writable: true,
  });

  if (typeof globalThis.window === "undefined") {
    Object.defineProperty(globalThis, "window", {
      value: {
        location: { hash: "", href: "https://example.test/", pathname: "/", search: "" },
        history: { replaceState: () => undefined },
      },
      configurable: true,
      writable: true,
    });
  }

  if (typeof globalThis.document === "undefined") {
    Object.defineProperty(globalThis, "document", {
      value: {
        title: "",
        visibilityState: "visible",
        documentElement: { setAttribute: () => undefined },
        addEventListener: () => undefined,
      },
      configurable: true,
      writable: true,
    });
  }

  Object.defineProperty(globalThis, "requestAnimationFrame", {
    value: (cb: FrameRequestCallback) => {
      cb(0);
      return 1;
    },
    configurable: true,
    writable: true,
  });

  Object.defineProperty(globalThis, "cancelAnimationFrame", {
    value: () => undefined,
    configurable: true,
    writable: true,
  });
}

describe("appStore concurrency and pagination guards", () => {
  let useAppStore: typeof import("./appStore").useAppStore;
  let capturedOnRemoteEvent: ((hostId: string, event: RemoteEvent) => void) | null = null;
  let capturedOnStateChange: ((hostId: string, state: HostConnectionState) => void) | null = null;
  let clientState: HostConnectionState = {
    status: "online",
    path: "lan",
    transport: "lan_wt",
    endpoint: "127.0.0.1",
  };
  let cachedChatResponse:
    | { snapshotJson: string; revision: number; savedAtMs: number }
    | undefined = undefined;
  let requestHandler: (cmd: Record<string, unknown>) => Promise<unknown> = async () => ({
    ok: true,
  });
  const requestLog: Array<Record<string, unknown>> = [];
  const deletedSnapshotKeys: string[] = [];
  let storedSnapshotEntries: Array<{ key: string; value: unknown }> = [];

  const mockClient = {
    getState: () => clientState,
    request: vi.fn((cmd: Record<string, unknown>) => {
      requestLog.push(cmd);
      return requestHandler(cmd);
    }),
  };

  function emitRemoteEvent(hostId: string, event: RemoteEvent): void {
    if (!capturedOnRemoteEvent) {
      throw new Error("bootstrap did not register onRemoteEvent");
    }
    capturedOnRemoteEvent(hostId, event);
  }

  function emitStateChange(hostId: string, state: HostConnectionState): void {
    if (!capturedOnStateChange) {
      throw new Error("bootstrap did not register onStateChange");
    }
    clientState = state;
    capturedOnStateChange(hostId, state);
  }

  beforeAll(async () => {
    installBrowserStubs();

    vi.doMock("../wasm/loader", () => ({
      WasmChatReplica: FakeWasmChatReplica,
      ensureWasmReady: vi.fn(async () => undefined),
    }));

    vi.doMock("../storage/snapshotCache", () => ({
      loadCachedChatSnapshot: vi.fn(async () => cachedChatResponse),
      loadCachedHostData: vi.fn(async () => undefined),
      saveCachedChatSnapshot: vi.fn(async () => undefined),
      saveCachedHostData: vi.fn(async () => undefined),
    }));

    vi.doMock("../storage/vault", () => ({
      STORE_SNAPSHOTS: "snapshots",
      idbDelete: vi.fn(async (_store: string, key: string) => {
        deletedSnapshotKeys.push(key);
      }),
      idbAllEntries: vi.fn(async () => storedSnapshotEntries),
    }));

    vi.doMock("../storage/pushVault", () => ({
      deleteHostPushKey: vi.fn(async () => undefined),
      getOrCreateHostPushKeyB64: vi.fn(async () => ""),
    }));

    vi.doMock("../transport/happyEyeballs", () => ({
      queryLocalNetworkPermission: vi.fn(async () => "unsupported"),
    }));

    vi.doMock("../transport/webPush", () => ({
      buildWebPushRelayEndpoint: vi.fn(() => ""),
      ensureBrowserPushSubscriptionForRelay: vi.fn(),
      getExistingPushSubscription: vi.fn(async () => null),
      isWebPushSupported: vi.fn(() => false),
      resolveWebPushRelay: vi.fn(),
      serializePushSubscription: vi.fn(() => ""),
      unsubscribeBrowserPush: vi.fn(async () => undefined),
    }));

    vi.doMock("../transport/manager", () => ({
      remoteManager: {
        init: vi.fn(
          async (callbacks: {
            onStateChange: (hostId: string, state: HostConnectionState) => void;
            onRemoteEvent: (hostId: string, event: RemoteEvent) => void;
          }) => {
            capturedOnStateChange = callbacks.onStateChange;
            capturedOnRemoteEvent = callbacks.onRemoteEvent;
            return {
              deviceId: "dev-test",
              formattedDeviceId: "DEV-TEST",
              hosts: [],
            };
          },
        ),
        getClient: vi.fn((hostId: string) => (hostId === "host-1" ? mockClient : undefined)),
        forgetHost: vi.fn(async () => []),
        shutdownAll: vi.fn(),
        setGlobalNetworkPreference: vi.fn(),
        retryHost: vi.fn(),
      },
    }));

    const storeMod = await import("./appStore");
    useAppStore = storeMod.useAppStore;
    await useAppStore.getState().bootstrap();
  });

  beforeEach(() => {
    vi.useRealTimers();
    clientState = {
      status: "online",
      path: "lan",
      transport: "lan_wt",
      endpoint: "127.0.0.1",
    };
    cachedChatResponse = undefined;
    storedSnapshotEntries = [];
    deletedSnapshotKeys.length = 0;
    useAppStore.getState().closeSelectedChat();
    useAppStore.getState().closeSubagent();
    useAppStore.getState().closeBgTask();
    requestLog.length = 0;
    FakeWasmChatReplica.subagentInitCalls.length = 0;
    FakeWasmChatReplica.created.length = 0;
    mockClient.request.mockClear();
  });

  it("ignores stale chat_attach and chat_load_page responses after switching chats", async () => {
    const attachA1 = createDeferred<unknown>();
    const attachB = createDeferred<unknown>();
    const attachA2 = createDeferred<unknown>();
    const stalePageA = createDeferred<unknown>();
    let attachACount = 0;

    requestHandler = async (cmd) => {
      if (cmd.op === "chat_attach" && cmd.chatId === "chat-a") {
        attachACount += 1;
        return attachACount === 1 ? attachA1.promise : attachA2.promise;
      }
      if (cmd.op === "chat_attach" && cmd.chatId === "chat-b") {
        return attachB.promise;
      }
      if (cmd.op === "chat_load_page" && cmd.chatId === "chat-a") {
        return stalePageA.promise;
      }
      return { ok: true };
    };

    const pA1 = useAppStore.getState().selectChat("host-1", "chat-a", false);
    await vi.waitFor(() => {
      expect(attachACount).toBe(1);
    });

    const pB = useAppStore.getState().selectChat("host-1", "chat-b", false);

    attachB.resolve({
      mode: "snapshot",
      snapshot: makeSnapshot("chat-b", 3, 0, ["b-0", "b-1"]),
    });
    await pB;

    expect(useAppStore.getState().selectedChat).toEqual({ hostId: "host-1", chatId: "chat-b" });
    expect(useAppStore.getState().chatRender?.chatId).toBe("chat-b");

    // Delayed chat-a response must not clobber chat-b.
    attachA1.resolve({
      mode: "snapshot",
      snapshot: makeSnapshot("chat-a", 1, 0, ["a-stale"]),
    });
    await pA1;

    expect(useAppStore.getState().selectedChat).toEqual({ hostId: "host-1", chatId: "chat-b" });
    expect(useAppStore.getState().chatRender?.chatId).toBe("chat-b");

    // Switching back to chat-a starts a fresh generation with older history, then switching away
    // before chat_load_page finishes must not mutate chat-b.
    const pA2 = useAppStore.getState().selectChat("host-1", "chat-a", false);
    attachA2.resolve({
      mode: "snapshot",
      snapshot: makeSnapshot("chat-a", 9, 4, ["a-4", "a-5"], 6),
    });
    await pA2;

    expect(useAppStore.getState().chatRender?.chatId).toBe("chat-a");
    expect(useAppStore.getState().chatRender?.revision).toBe(9);

    const pOlderA = useAppStore.getState().loadOlderChatPage();
    const attachB2 = createDeferred<unknown>();
    requestHandler = async (cmd) => {
      if (cmd.op === "chat_attach" && cmd.chatId === "chat-b") {
        return attachB2.promise;
      }
      return { ok: true };
    };

    const pB2 = useAppStore.getState().selectChat("host-1", "chat-b", false);
    attachB2.resolve({
      mode: "snapshot",
      snapshot: makeSnapshot("chat-b", 4, 0, ["b-0", "b-1"]),
    });
    await pB2;

    stalePageA.resolve(makeSnapshot("chat-a", 9, 2, ["a-2", "a-3"], 6));
    await pOlderA;

    expect(useAppStore.getState().selectedChat).toEqual({ hostId: "host-1", chatId: "chat-b" });
    expect(useAppStore.getState().chatRender?.chatId).toBe("chat-b");
    expect(useAppStore.getState().chatRender?.rows).toHaveLength(2);
  });

  it("suppresses duplicate concurrent loadOlderChatPage requests and rejects stale epochs", async () => {
    const olderPage1 = createDeferred<unknown>();
    const olderPage2 = createDeferred<unknown>();
    let pageCalls = 0;

    requestHandler = async (cmd) => {
      if (cmd.op === "chat_attach") {
        return {
          mode: "snapshot",
          snapshot: makeSnapshot("chat-paged", 5, 4, ["m-4", "m-5"], 6),
        };
      }
      if (cmd.op === "chat_load_page") {
        pageCalls += 1;
        return pageCalls === 1 ? olderPage1.promise : olderPage2.promise;
      }
      return { ok: true };
    };

    await useAppStore.getState().selectChat("host-1", "chat-paged", false);
    expect(useAppStore.getState().chatRender?.startIndex).toBe(4);
    expect(useAppStore.getState().chatRender?.hasOlder).toBe(true);

    // Concurrent clicks must only dispatch one chat_load_page RPC.
    const firstLoad = useAppStore.getState().loadOlderChatPage();
    const duplicateLoad = useAppStore.getState().loadOlderChatPage();

    expect(pageCalls).toBe(1);

    olderPage1.resolve(makeSnapshot("chat-paged", 5, 2, ["m-2", "m-3"], 6));
    await Promise.all([firstLoad, duplicateLoad]);

    expect(useAppStore.getState().chatRender?.startIndex).toBe(2);
    expect(useAppStore.getState().chatRender?.rows).toHaveLength(4);

    // If epoch advances mid-flight, the returning older page is rejected without mutating state.
    const activeReplica = FakeWasmChatReplica.created.at(-1);
    expect(activeReplica).toBeDefined();

    const staleLoad = useAppStore.getState().loadOlderChatPage();
    expect(pageCalls).toBe(2);

    activeReplica?.bumpEpochForTest();
    olderPage2.resolve(makeSnapshot("chat-paged", 5, 0, ["m-0", "m-1"], 6));
    await staleLoad;

    expect(useAppStore.getState().chatRender?.startIndex).toBe(2);
    expect(useAppStore.getState().chatRender?.rows).toHaveLength(4);
  });

  it("recovers from subagent_patch gaps with singleflight re-attach and guards subagent pagination", async () => {
    const resyncAttach = createDeferred<unknown>();
    const olderSubPage = createDeferred<unknown>();
    const reboundSubPage = createDeferred<unknown>();
    let attachCalls = 0;
    let pageCalls = 0;

    requestHandler = async (cmd) => {
      if (cmd.op === "subagent_attach") {
        attachCalls += 1;
        if (attachCalls === 1) {
          return {
            subagentId: "sub-1",
            summary: makeSubagentSummary("sub-1"),
            view: makeSnapshot("chat-1", 1, 4, ["s-4", "s-5"], 6),
          };
        }
        return resyncAttach.promise;
      }
      if (cmd.op === "subagent_load_page") {
        pageCalls += 1;
        return pageCalls === 1 ? olderSubPage.promise : reboundSubPage.promise;
      }
      return { ok: true };
    };

    await useAppStore.getState().openSubagent("host-1", "chat-1", "sub-1");

    expect(FakeWasmChatReplica.subagentInitCalls).toEqual([
      { subagentId: "sub-1", chatId: "chat-1" },
    ]);
    expect(useAppStore.getState().subagentDrawer?.hasOlder).toBe(true);

    // Burst of two gapped subagent patches triggers only one singleflight subagent_attach resync.
    emitRemoteEvent("host-1", {
      type: "subagent_patch",
      chatId: "chat-1",
      subagentId: "sub-1",
      patch: { sessionId: "chat-1", fromRevision: 5, toRevision: 6, ops: [] },
    });
    emitRemoteEvent("host-1", {
      type: "subagent_patch",
      chatId: "chat-1",
      subagentId: "sub-1",
      patch: { sessionId: "chat-1", fromRevision: 6, toRevision: 7, ops: [] },
    });

    expect(attachCalls).toBe(2);

    resyncAttach.resolve({
      subagentId: "sub-1",
      summary: makeSubagentSummary("sub-1", "Worker Resynced"),
      view: makeSnapshot("chat-1", 7, 4, ["s-4", "s-5"], 6),
    });

    await vi.waitFor(() => {
      expect(useAppStore.getState().subagentDrawer?.summary?.label).toBe("Worker Resynced");
    });

    // Duplicate loadOlderSubagentPage calls collapse to one RPC and update drawer rows.
    const load1 = useAppStore.getState().loadOlderSubagentPage();
    const load2 = useAppStore.getState().loadOlderSubagentPage();
    expect(pageCalls).toBe(1);

    olderSubPage.resolve(makeSnapshot("chat-1", 7, 2, ["s-2", "s-3"], 6));
    await Promise.all([load1, load2]);

    const parsedRows = JSON.parse(useAppStore.getState().subagentDrawer?.rowsJson ?? "{}") as {
      startIndex: number;
      rows: unknown[];
    };
    expect(parsedRows.startIndex).toBe(2);
    expect(parsedRows.rows).toHaveLength(4);

    // Rebinding mid-flight rejects older page responses from the previous subagent ID.
    const inflightBeforeRebind = useAppStore.getState().loadOlderSubagentPage();
    expect(pageCalls).toBe(2);

    emitRemoteEvent("host-1", {
      type: "subagent_rebound",
      chatId: "chat-1",
      oldId: "sub-1",
      newId: "sub-canon",
    });

    expect(useAppStore.getState().subagentDrawer?.subagentId).toBe("sub-canon");

    reboundSubPage.resolve(makeSnapshot("chat-1", 7, 0, ["s-0", "s-1"], 6));
    await inflightBeforeRebind;

    const rowsAfterRebind = JSON.parse(
      useAppStore.getState().subagentDrawer?.rowsJson ?? "{}",
    ) as {
      startIndex: number;
      rows: unknown[];
    };
    expect(rowsAfterRebind.startIndex).toBe(2);
    expect(rowsAfterRebind.rows).toHaveLength(4);
  });

  it("aborts prompt_submit when waking a hibernated chat fails and submits when wake succeeds", async () => {
    let failWake = true;
    requestHandler = async (cmd) => {
      if (cmd.op === "chat_get_cached_view") {
        return makeSnapshot("chat-hib", 2, 0, ["m-0"]);
      }
      if (cmd.op === "chat_load") {
        if (failWake) throw new Error("provider unavailable");
        return { ok: true };
      }
      if (cmd.op === "chat_attach") {
        return { mode: "snapshot", snapshot: makeSnapshot("chat-hib", 2, 0, ["m-0"]) };
      }
      if (cmd.op === "host_info") {
        return {
          hostId: "host-1",
          hostName: "Studio",
          platform: "macos",
          appVersion: "3.0.0",
          protocolVersion: 3,
          lanAddresses: [],
          workspaces: [],
          providers: [],
          providerQuotas: [],
          chats: [],
        };
      }
      if (cmd.op === "feed_snapshot") {
        return [];
      }
      return { ok: true };
    };

    await useAppStore.getState().selectChat("host-1", "chat-hib", true);
    expect(useAppStore.getState().chatRender?.isHibernatedPreview).toBe(true);

    requestLog.length = 0;
    await expect(
      useAppStore.getState().sendPrompt("Run build", [], [], "auto"),
    ).rejects.toThrow("provider unavailable");

    // Must NOT have sent prompt_submit after chat_load failed.
    expect(requestLog.map((c) => c.op)).toEqual(["chat_load"]);

    // When wake succeeds, chat_load -> chat_attach -> prompt_submit runs in order.
    failWake = false;
    requestLog.length = 0;
    await useAppStore.getState().sendPrompt("Run build", [], [], "auto");
    expect(requestLog.some((c) => c.op === "chat_load")).toBe(true);
    expect(requestLog.some((c) => c.op === "chat_attach")).toBe(true);
    expect(requestLog.some((c) => c.op === "prompt_submit")).toBe(true);
  });

  it("fetches chat_get_cached_view on reconnect for a hibernated chat opened offline", async () => {
    clientState = { status: "offline" };
    requestHandler = async (cmd) => {
      if (cmd.op === "chat_get_cached_view") {
        return makeSnapshot("chat-offline-hib", 4, 0, ["h-0", "h-1"]);
      }
      return { ok: true };
    };

    await useAppStore.getState().selectChat("host-1", "chat-offline-hib", true);
    expect(useAppStore.getState().chatRender).toBeNull();
    expect(useAppStore.getState().chatLoading).toBe(false);
    expect(useAppStore.getState().chatError).toBe("Host is currently offline.");

    emitStateChange("host-1", {
      status: "online",
      path: "lan",
      transport: "lan_wt",
      endpoint: "127.0.0.1",
    });

    await vi.waitFor(() => {
      expect(useAppStore.getState().chatRender?.chatId).toBe("chat-offline-hib");
    });
    expect(useAppStore.getState().chatRender?.isHibernatedPreview).toBe(true);
    expect(useAppStore.getState().chatError).toBeNull();
    expect(requestLog.some((c) => c.op === "chat_get_cached_view")).toBe(true);
  });

  it("avoids double host_info on connect via HostReady and falls back after 2s when absent", async () => {
    vi.useFakeTimers();
    requestHandler = async (cmd) => {
      if (cmd.op === "host_info") {
        return {
          hostId: "host-1",
          hostName: "Studio",
          platform: "macos",
          appVersion: "3.0.0",
          protocolVersion: 3,
          lanAddresses: [],
          workspaces: [],
          providers: [],
          providerQuotas: [],
          chats: [],
        };
      }
      if (cmd.op === "feed_snapshot") {
        return [];
      }
      return { ok: true };
    };

    emitStateChange("host-1", {
      status: "online",
      path: "lan",
      transport: "lan_wt",
      endpoint: "127.0.0.1",
    });

    // No eager host_info / feed_snapshot RPCs immediately on online.
    expect(requestLog).toHaveLength(0);

    // HostReady cancels fallback and fetches ONLY feed_snapshot.
    emitRemoteEvent("host-1", {
      type: "host_ready",
      info: {
        hostId: "host-1",
        hostName: "Studio",
        platform: "macos",
        appVersion: "3.0.0",
        protocolVersion: 3,
        lanAddresses: [],
        workspaces: [],
        providers: [],
        providerQuotas: [],
        chats: [],
      },
    });
    await vi.advanceTimersByTimeAsync(2_500);

    expect(requestLog.filter((c) => c.op === "host_info")).toHaveLength(0);
    expect(requestLog.filter((c) => c.op === "feed_snapshot")).toHaveLength(1);

    // On a subsequent reconnect with NO HostReady, the 2s fallback fetches both.
    requestLog.length = 0;
    emitStateChange("host-1", {
      status: "online",
      path: "relay",
      transport: "relay",
      endpoint: "wss://relay.test",
    });
    expect(requestLog).toHaveLength(0);

    await vi.advanceTimersByTimeAsync(2_000);
    expect(requestLog.filter((c) => c.op === "host_info")).toHaveLength(1);
    expect(requestLog.filter((c) => c.op === "feed_snapshot")).toHaveLength(1);
    vi.useRealTimers();
  });

  it("handles provider_quotas, verifies catchup currentRevision, and syncs remote hibernation", async () => {
    const cachedSnap = makeSnapshot("chat-catchup", 5, 0, ["m-0"]);
    cachedChatResponse = {
      snapshotJson: JSON.stringify(cachedSnap),
      revision: 5,
      savedAtMs: 100,
    };

    let attachAttempt = 0;
    requestHandler = async (cmd) => {
      if (cmd.op === "chat_attach") {
        attachAttempt += 1;
        if (attachAttempt === 1) {
          // Return mismatched currentRevision (9 != 5) to trigger single full-snapshot fallback.
          return { mode: "catchup", patches: [], currentRevision: 9 };
        }
        return {
          mode: "snapshot",
          snapshot: makeSnapshot("chat-catchup", 9, 0, ["m-0", "m-1"]),
        };
      }
      return { ok: true };
    };

    await useAppStore.getState().selectChat("host-1", "chat-catchup", false);
    expect(attachAttempt).toBe(2);
    expect(useAppStore.getState().chatRender?.revision).toBe(9);
    expect(useAppStore.getState().chatRender?.rows).toHaveLength(2);

    // Provider quotas event updates hostData.
    emitRemoteEvent("host-1", {
      type: "provider_quotas",
      quotas: [
        {
          providerId: "claude",
          providerType: "claude",
          status: "ok",
          windows: [],
          checkedAtMs: 100,
          updatedAtMs: 100,
        },
      ],
    });
    expect(useAppStore.getState().hostData["host-1"]?.providerQuotas).toHaveLength(1);

    // Remote chat_summary_changed marking chat hibernated updates active chat preview flag.
    emitRemoteEvent("host-1", {
      type: "chat_summary_changed",
      summary: {
        chatId: "chat-catchup",
        workspaceId: "ws-1",
        providerId: "claude",
        title: "Catchup",
        lifecycle: "open",
        chatType: "main",
        phase: "idle",
        isHibernated: true,
        hasPendingPermission: false,
        hasPendingQuestion: false,
        hasPendingUrlElicitation: false,
        hasArtifactReview: false,
        hasUnread: false,
        activeSubagentCount: 0,
        activeBgTaskCount: 0,
        planCompleted: 0,
        planTotal: 0,
        changedFilesCount: 0,
        createdAtMs: 1,
        updatedAtMs: 2,
      },
    });
    expect(useAppStore.getState().chatRender?.isHibernatedPreview).toBe(true);

    // Closing active chat sends queue_set_editing(null) before chat_detach.
    requestLog.length = 0;
    useAppStore.getState().closeSelectedChat();
    expect(requestLog.map((c) => c.op)).toEqual(["queue_set_editing", "chat_detach"]);
  });

  it("recovers background task drawer on reconnect and evicts snapshot cache on delete/forget", async () => {
    let bgAttachCalls = 0;
    requestHandler = async (cmd) => {
      if (cmd.op === "background_task_attach") {
        bgAttachCalls += 1;
        return {
          sessionId: "chat-1",
          taskId: "task-1",
          summary: {
            taskId: "task-1",
            groupId: "g-1",
            turn: 1,
            taskType: "command",
            label: "build",
            status: "running",
            startedAtMs: 100,
          },
          chunks: [{ text: `attempt-${bgAttachCalls}\n` }],
          truncated: false,
          streaming: true,
        };
      }
      return { ok: true };
    };

    await useAppStore.getState().openBgTask("host-1", "chat-1", "task-1");
    expect(bgAttachCalls).toBe(1);
    expect(useAppStore.getState().bgTaskDrawer?.snapshot?.chunks[0]?.text).toBe("attempt-1\n");

    emitStateChange("host-1", {
      status: "online",
      path: "lan",
      transport: "lan_wt",
      endpoint: "127.0.0.1",
    });

    await vi.waitFor(() => {
      expect(bgAttachCalls).toBe(2);
    });
    expect(useAppStore.getState().bgTaskDrawer?.snapshot?.chunks[0]?.text).toBe("attempt-2\n");

    // chat_deleted evicts chat snapshot cache.
    emitRemoteEvent("host-1", { type: "chat_deleted", chatId: "chat-evict" });
    await vi.waitFor(() => {
      expect(deletedSnapshotKeys).toContain("chat:host-1:chat-evict");
    });

    // forgetHost evicts host catalog and all chat snapshots belonging to that host.
    deletedSnapshotKeys.length = 0;
    storedSnapshotEntries = [
      { key: "host:host-1", value: {} },
      { key: "chat:host-1:c1", value: {} },
      { key: "chat:host-1:c2", value: {} },
      { key: "chat:host-2:c1", value: {} },
    ];
    await useAppStore.getState().forgetHost("host-1");

    expect(deletedSnapshotKeys).toContain("host:host-1");
    expect(deletedSnapshotKeys).toContain("chat:host-1:c1");
    expect(deletedSnapshotKeys).toContain("chat:host-1:c2");
    expect(deletedSnapshotKeys).not.toContain("chat:host-2:c1");
  });
});
