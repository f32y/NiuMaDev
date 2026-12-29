/// <reference types="node" />
import { readFileSync } from "node:fs";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { initSync } from "../wasm/loader";
import { normalizeRelayOrigins } from "./relayWebSocket";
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

  it("caches and expires relay tickets with safety margin", () => {
    const key = "https://relay.test|abc";
    putCachedRelayTicket(key, "tok-fresh", Date.now() + 30_000);
    expect(getCachedRelayTicket(key)).toBe("tok-fresh");

    putCachedRelayTicket(key, "tok-expiring", Date.now() + 2_000);
    expect(getCachedRelayTicket(key)).toBeNull();

    clearCachedRelayTicket(key);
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
});
