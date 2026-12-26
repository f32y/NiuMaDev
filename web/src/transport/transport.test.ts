/// <reference types="node" />
import { readFileSync } from "node:fs";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { getRelayUrls } from "../protocol/types";
import { WasmConnectionRetryPolicy, initSync } from "../wasm/loader";
import { orderRelayUrls } from "./happyEyeballs";
import { normalizeWssEndpoint } from "./lanWebSocket";
import { normalizeRelayOrigins } from "./relayWebSocket";
import {
  clearCachedRelayTicket,
  getCachedRelayTicket,
  putCachedRelayTicket,
} from "./vaultSync";
import { resolveWebPushRelay } from "./webPush";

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
});
