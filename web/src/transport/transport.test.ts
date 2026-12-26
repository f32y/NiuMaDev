/// <reference types="node" />
import { readFileSync } from "node:fs";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { extractTrailingAtMention } from "../components/Composer";
import { isValidPairingUri } from "../components/PairingModal";
import { formatWorkGroupTitle } from "../components/TranscriptRow";
import {
  WS_CLOSE_DEVICE_REVOKED,
  WS_CLOSE_HOST_OFFLINE,
  WS_CLOSE_KEEPALIVE_TIMEOUT,
  WS_CLOSE_PAIRING_FAILED,
  WS_CLOSE_RELAY_QUOTA,
  WS_CLOSE_VERSION_MISMATCH,
  type WorkGroupRow,
} from "../protocol/generated";
import { getRelayUrls } from "../protocol/types";
import { WebVault, buildHostRecordFromPairing } from "../storage/vault";
import { WasmConnectionRetryPolicy, WasmDeviceKey, initSync } from "../wasm/loader";
import { orderRelayUrls, pickHigherPriorityError } from "./happyEyeballs";
import { normalizeWssEndpoint } from "./lanWebSocket";
import { normalizeRelayOrigins } from "./relayWebSocket";
import {
  TransportDialError,
  classifyWsClose,
  classifyWsCloseCode,
  getTransportConstants,
} from "./types";
import {
  clearCachedRelayTicket,
  getCachedRelayTicket,
  putCachedRelayTicket,
} from "./vaultSync";
import {
  PushRegistrationTracker,
  computeWebPushFingerprint,
  resolveWebPushRelay,
} from "./webPush";

describe("web transport utilities", () => {
  beforeAll(() => {
    const wasmBytes = readFileSync(new URL("../wasm/nmd_web_core_bg.wasm", import.meta.url));
    initSync({ module: wasmBytes });
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("normalizes relay HTTP and WS origins cleanly", () => {
    expect(normalizeRelayOrigins("https://relay.f32.io/")).toEqual({
      httpOrigin: "https://relay.f32.io",
      wsOrigin: "wss://relay.f32.io",
    });

    expect(normalizeRelayOrigins("wss://relay.f32.io/sub/")).toEqual({
      httpOrigin: "https://relay.f32.io/sub",
      wsOrigin: "wss://relay.f32.io/sub",
    });

    expect(normalizeRelayOrigins("http://127.0.0.1:8787")).toEqual({
      httpOrigin: "http://127.0.0.1:8787",
      wsOrigin: "ws://127.0.0.1:8787",
    });
  });

  it("normalizes custom LAN WSS URLs", () => {
    expect(normalizeWssEndpoint("https://studio.tailnet.ts.net")).toBe(
      "wss://studio.tailnet.ts.net/v3",
    );
    expect(normalizeWssEndpoint("wss://studio.tailnet.ts.net/v3")).toBe(
      "wss://studio.tailnet.ts.net/v3",
    );
  });

  it("caches and expires relay tickets with safety margin", () => {
    const key = "https://relay.test|abc";
    putCachedRelayTicket(key, "tok-fresh", Date.now() + 30_000);
    expect(getCachedRelayTicket(key)).toBe("tok-fresh");

    putCachedRelayTicket(key, "tok-expiring", Date.now() + 2_000);
    expect(getCachedRelayTicket(key)).toBeNull();

    clearCachedRelayTicket(key);
  });

  it("deduplicates relay URLs and promotes sticky preferred winner first", () => {
    const relay = {
      url: "https://relay-vps.example.com",
      accessKey: "secret",
      fallbackUrls: ["https://nmd-relay.f32.io", "https://relay-vps.example.com"],
    };

    expect(getRelayUrls(relay)).toEqual([
      "https://relay-vps.example.com",
      "https://nmd-relay.f32.io",
    ]);

    expect(orderRelayUrls(relay, "https://nmd-relay.f32.io")).toEqual([
      "https://nmd-relay.f32.io",
      "https://relay-vps.example.com",
    ]);
  });

  it("drives reconnect backoff and preface-drop escalation through WasmConnectionRetryPolicy", () => {
    const policy = new WasmConnectionRetryPolicy();

    expect(JSON.parse(policy.dialStateJson())).toEqual({ status: "connecting" });

    const offline1 = JSON.parse(
      policy.recordFailureJson(JSON.stringify({ kind: "host_offline" })),
    ) as { nextState: { status: string }; retryAfterMs: number };
    expect(offline1.nextState).toEqual({ status: "offline" });
    expect(offline1.retryAfterMs).toBe(15_000);
    expect(JSON.parse(policy.dialStateJson())).toEqual({ status: "reconnecting" });

    policy.resetAttempt();
    expect(JSON.parse(policy.dialStateJson())).toEqual({ status: "connecting" });

    const drop1 = JSON.parse(
      policy.recordFailureJson(JSON.stringify({ kind: "closed_after_preface" })),
    ) as { nextState: null; retryAfterMs: number; consecutivePrefaceDrops: number };
    expect(drop1).toEqual({ nextState: null, retryAfterMs: 1_000, consecutivePrefaceDrops: 1 });

    const drop2 = JSON.parse(
      policy.recordFailureJson(JSON.stringify({ kind: "closed_after_preface" })),
    ) as { nextState: { status: string }; retryAfterMs: null; consecutivePrefaceDrops: number };
    expect(drop2).toEqual({
      nextState: { status: "refused" },
      retryAfterMs: null,
      consecutivePrefaceDrops: 0,
    });

    policy.onConnected();
    expect(JSON.parse(policy.dialStateJson())).toEqual({ status: "connecting" });
    policy.free();
  });

  it("skips 501 pure-WS VPS relay and resolves Cloudflare relay for Web Push", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: string | URL) => {
        const url = String(input);

        if (url.startsWith("https://relay-vps.example.com/")) {
          return new Response(JSON.stringify({ error: "webpush_not_configured" }), {
            status: 501,
          });
        }

        return new Response(JSON.stringify({ publicKey: "BTestVapidKey123" }), {
          status: 200,
        });
      }),
    );

    const resolved = await resolveWebPushRelay({
      url: "https://relay-vps.example.com",
      accessKey: "secret",
      fallbackUrls: ["https://nmd-relay.f32.io"],
    });

    expect(resolved).toEqual({
      relayUrl: "https://nmd-relay.f32.io",
      vapidPublicKey: "BTestVapidKey123",
    });
  });

  it("classifies WS close codes including 4429 and ranks dial errors via WASM", () => {
    const tc = getTransportConstants();
    expect(tc.lanDialTimeoutMs).toBe(3_000);
    expect(tc.relayDialTimeoutMs).toBe(12_000);
    expect(tc.rpcTimeoutMs).toBe(20_000);
    expect(tc.keepaliveIdleMs).toBe(25_000);
    expect(tc.keepalivePongTimeoutMs).toBe(5_000);
    expect(tc.earlyBinaryBufferCap).toBe(16);
    expect(tc.relayToLanUpgradeIntervalMs).toBe(120_000);

    expect(classifyWsCloseCode(WS_CLOSE_RELAY_QUOTA, "", false)).toEqual({
      kind: "relay_quota_exceeded",
    });
    expect(classifyWsCloseCode(WS_CLOSE_DEVICE_REVOKED, "", false)).toEqual({
      kind: "device_revoked",
    });
    expect(classifyWsCloseCode(WS_CLOSE_HOST_OFFLINE, "", false)).toEqual({
      kind: "host_offline",
    });
    expect(classifyWsCloseCode(WS_CLOSE_VERSION_MISMATCH, "", false)).toEqual({
      kind: "version_mismatch",
    });
    expect(classifyWsCloseCode(WS_CLOSE_KEEPALIVE_TIMEOUT, "", false)).toEqual({
      kind: "keepalive_timeout",
    });
    expect(classifyWsClose(WS_CLOSE_PAIRING_FAILED, "bad psk", false).dialErrorKind).toBe("auth");
    expect(classifyWsCloseCode(1006, "", true)).toEqual({ kind: "closed_after_preface" });

    const transportErr = new TransportDialError("transport", "net");
    const quotaErr = new TransportDialError("relay_quota_exceeded", "quota");
    const offlineErr = new TransportDialError("host_offline", "offline");
    expect(pickHigherPriorityError(transportErr, quotaErr).code).toBe("relay_quota_exceeded");
    expect(pickHigherPriorityError(quotaErr, offlineErr).code).toBe("host_offline");
  });

  it("delegates vault hello_ms monotonicity and host hello endpoint merges to WASM", async () => {
    const vault = new WebVault();
    vault.setGuestMode(true);

    const record = buildHostRecordFromPairing(
      "pub-key",
      {
        hostId: "host-1",
        hostName: "Studio",
        platform: "macos",
        appVersion: "3.0.0",
        protocolVersion: 3,
        lanAddresses: ["192.168.1.10:47470"],
        lanWtCertHashes: [],
        lanWssUrls: [],
        relay: { url: "https://relay-a.example", accessKey: "rk" },
      },
      ["fallback-hash"],
      ["wss://fallback.example/v3"],
      1_000,
      1_000,
    );
    expect(record.lanWtCertHashes).toEqual(["fallback-hash"]);
    expect(record.lanWssUrls).toEqual(["wss://fallback.example/v3"]);

    await vault.upsertHost(record);

    // Backward clock skew still allocates strictly greater hello_ms.
    expect(await vault.allocateHelloMs("host-1", 500)).toBe(1_001);
    expect(await vault.allocateHelloMs("host-1", 2_000)).toBe(2_000);

    // Empty endpoints in hello preserve last known LAN/Relay routes.
    const preserved = await vault.applyHostHello("host-1", {
      hostId: "host-1",
      hostName: "Studio Pro",
      platform: "macos",
      appVersion: "3.0.1",
      protocolVersion: 3,
      lanAddresses: [],
      lanWtCertHashes: [],
      lanWssUrls: [],
    });
    expect(preserved?.hostName).toBe("Studio Pro");
    expect(preserved?.lanAddresses).toEqual(["192.168.1.10:47470"]);
    expect(preserved?.relay?.url).toBe("https://relay-a.example");
  });

  it("tracks push registration fingerprints, backoff schedule, exhaustion, and offline reset", () => {
    const tracker = new PushRegistrationTracker();
    const fp1 = computeWebPushFingerprint(
      "token-1",
      ["question_asked", "turn_finished"],
      "production",
      ["https://relay-1.example"],
    );
    const fp1Reordered = computeWebPushFingerprint(
      "token-1",
      ["turn_finished", "question_asked"],
      "production",
      ["https://relay-1.example"],
    );
    expect(fp1).toBe(fp1Reordered);

    const plan = tracker.planHost("h1", fp1, true, 1_000);
    expect(plan).toEqual({ action: "register", fingerprint: fp1 });
    tracker.markInFlight("h1", plan);
    expect(tracker.planHost("h1", fp1, true, 1_000)).toEqual({ action: "no_op" });

    let now = 1_000;
    for (const expectedDelay of [3_000, 6_000, 12_000, 24_000]) {
      expect(tracker.recordFailure("h1", plan, now)).toBe(expectedDelay);
      expect(tracker.planHost("h1", fp1, true, now + expectedDelay - 1)).toEqual({
        action: "no_op",
      });
      now += expectedDelay;
      const retry = tracker.planHost("h1", fp1, true, now);
      expect(retry).toEqual(plan);
      tracker.markInFlight("h1", retry);
    }

    // Fifth failure exhausts automatic retries for the same fingerprint.
    expect(tracker.recordFailure("h1", plan, now)).toBeNull();
    expect(tracker.planHost("h1", fp1, true, now + 100_000)).toEqual({ action: "no_op" });

    // Changing fingerprint bypasses exhaustion and succeeds.
    const fp2 = computeWebPushFingerprint("token-1", ["turn_finished"], "production", [
      "https://relay-1.example",
    ]);
    const plan2 = tracker.planHost("h1", fp2, true, now + 100_000);
    expect(plan2).toEqual({ action: "register", fingerprint: fp2 });
    tracker.markInFlight("h1", plan2);
    expect(tracker.recordSuccess("h1", plan2)).toBe(true);
    expect(tracker.planHost("h1", fp2, true, now + 100_000)).toEqual({ action: "no_op" });

    // Offline clears state so reconnect registers again.
    tracker.onHostOffline("h1");
    expect(tracker.planHost("h1", fp2, true, now + 100_000)).toEqual({
      action: "register",
      fingerprint: fp2,
    });
  });

  it("matches Desktop @-mention boundaries, WASM pairing URI validation, and semantic work group titles", () => {
    expect(extractTrailingAtMention("@src/app.ts")).toEqual({ atIndex: 0, query: "src/app.ts" });
    expect(extractTrailingAtMention("open(@src/app.ts")).toEqual({
      atIndex: 5,
      query: "src/app.ts",
    });
    expect(extractTrailingAtMention("请查看（@src/app.ts")).toEqual({
      atIndex: 4,
      query: "src/app.ts",
    });
    expect(extractTrailingAtMention("检查：@foo.rs")).toEqual({ atIndex: 3, query: "foo.rs" });
    expect(extractTrailingAtMention("user@example.com")).toBeNull();

    const hostKey = WasmDeviceKey.generate();
    const pkB64Url = hostKey
      .publicKeyB64()
      .replace(/\+/g, "-")
      .replace(/\//g, "_")
      .replace(/=+$/g, "");
    const psk = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE";
    const uri = `nmd://pair?v=3&h=${hostKey.deviceId()}&pk=${pkB64Url}&psk=${psk}&n=Host&lan=192.168.1.5:47470`;
    expect(isValidPairingUri(uri)).toBe(true);
    expect(isValidPairingUri(`https://nmd.f32.io/#pair=${encodeURIComponent(uri)}`)).toBe(true);
    expect(isValidPairingUri("https://nmd.f32.io/#pair=not-valid")).toBe(false);
    expect(isValidPairingUri("nmd://other")).toBe(false);
    hostKey.free();

    const completedGroup: WorkGroupRow = {
      id: "wg-1",
      turn: 1,
      steps: [],
      isStreaming: false,
      completedCount: 3,
      failedCount: 0,
      activePreview: null,
      semanticSummary: "Analyzed 2 files, edited app.ts",
    };
    expect(formatWorkGroupTitle(completedGroup)).toBe("Analyzed 2 files, edited app.ts");
    expect(formatWorkGroupTitle({ ...completedGroup, failedCount: 1 })).toBe(
      "Analyzed 2 files, edited app.ts (1 failed)",
    );
    expect(
      formatWorkGroupTitle({
        ...completedGroup,
        isStreaming: true,
        activePreview: "Running tests...",
      }),
    ).toBe("Running tests...");
  });
});
