/// <reference types="node" />
import { readFileSync } from "node:fs";
import { beforeAll, describe, expect, it } from "vitest";
import { initSync, openSealedPushJson } from "../wasm/nmd_web_core";
import {
  MAX_SEALED_PUSH_BYTES,
  bytesToStandardBase64,
  openSealedPushPayload,
  sealPushPayloadForTest,
} from "./pushCrypto";

describe("pushCrypto ChaCha20-Poly1305 interop with Rust WASM", () => {
  beforeAll(() => {
    const wasmBytes = readFileSync(new URL("../wasm/nmd_web_core_bg.wasm", import.meta.url));
    initSync({ module: wasmBytes });
  });

  it("interoperates bit-for-bit with nmd_remote_core::open_push_payload", () => {
    const key = new Uint8Array(32).fill(7);
    const nonce = new Uint8Array(12).fill(3);
    const payload = {
      v: 3,
      host: "0123456789abcdef",
      chatId: "chat-42",
      pushType: "approval_needed" as const,
      title: "Approval needed",
      body: "Run cargo test?",
      at: 1730000000000,
    };

    const sealed = sealPushPayloadForTest(key, payload, nonce);

    // 1. Decrypt with Rust WASM (`nmd_remote_core::open_push_payload`)
    const openedByRust = JSON.parse(
      openSealedPushJson(sealed, bytesToStandardBase64(key), payload.host),
    ) as typeof payload;
    expect(openedByRust).toEqual(payload);

    // 2. Decrypt with pure-TS Service Worker helper (`@noble/ciphers`)
    const openedBySw = openSealedPushPayload(key, payload.host, sealed);
    expect(openedBySw).toEqual(payload);

    // 3. Wrong host AAD must fail authentication
    expect(() => openSealedPushPayload(key, "fedcba9876543210", sealed)).toThrow();

    // 4. Oversized payloads above 3072 bytes must be rejected before decoding
    expect(MAX_SEALED_PUSH_BYTES).toBe(3072);
    expect(() => openSealedPushPayload(key, payload.host, "A".repeat(3073))).toThrow();
  });
});
