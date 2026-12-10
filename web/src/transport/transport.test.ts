import { describe, expect, it } from "vitest";
import { normalizeWssEndpoint } from "./lanWebSocket";
import { normalizeRelayOrigins } from "./relayWebSocket";
import {
  clearCachedRelayTicket,
  getCachedRelayTicket,
  putCachedRelayTicket,
} from "./vaultSync";

describe("web transport utilities", () => {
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
});
