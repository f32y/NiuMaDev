/// <reference types="node" />
import { readFileSync } from "node:fs";
import { beforeAll, describe, expect, it } from "vitest";
import {
  WasmChatReplica,
  WasmDeviceKey,
  computeToolDiffJson,
  decodeBase64Url32,
  initSync,
  parsePairingUri,
  sha256Hex,
} from "./nmd_web_core";

function toBase64Url(stdBase64: string): string {
  return stdBase64.replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/g, "");
}

describe("nmd_web_core WASM module", () => {
  beforeAll(() => {
    const wasmBytes = readFileSync(new URL("./nmd_web_core_bg.wasm", import.meta.url));
    initSync({ module: wasmBytes });
  });

  it("generates and round-trips X25519 device keys", () => {
    const key = WasmDeviceKey.generate();
    const combined = key.toCombinedBytes();
    expect(combined.length).toBe(64);

    const restored = WasmDeviceKey.fromCombinedBytes(combined);
    expect(restored.deviceId()).toBe(key.deviceId());
    expect(restored.formattedDeviceId()).toBe(key.formattedDeviceId());
    expect(restored.publicKeyB64()).toBe(key.publicKeyB64());

    key.free();
    restored.free();
  });

  it("parses web #pair= URLs with WebTransport hashes and custom LAN WSS URLs", () => {
    const hostKey = WasmDeviceKey.generate();
    const pskB64 = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE";
    const wtHash = "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI";
    const innerUri =
      `nmd://pair?v=3&h=${hostKey.deviceId()}` +
      `&pk=${toBase64Url(hostKey.publicKeyB64())}&psk=${pskB64}` +
      `&n=Studio` +
      `&lan=192.168.1.10:17891` +
      `&wt=${wtHash}` +
      `&lanwss=${encodeURIComponent("wss://mac.tailnet.ts.net/v3")}` +
      `&r=${encodeURIComponent("https://relay-vps.f32.io")}` +
      `&rf=${encodeURIComponent("https://relay.f32.io")}` +
      `&rk=rk_test`;
    const webUrl = `https://nmd.f32.io/#pair=${encodeURIComponent(innerUri)}`;

    const parsed = JSON.parse(parsePairingUri(webUrl)) as {
      hostId: string;
      hostName: string;
      lanAddresses: string[];
      lanWtCertHashes: string[];
      lanWssUrls: string[];
      relay?: { url: string; accessKey: string; fallbackUrls?: string[] };
    };

    expect(parsed.hostId).toBe(hostKey.deviceId());
    expect(parsed.hostName).toBe("Studio");
    expect(parsed.lanAddresses).toEqual(["192.168.1.10:17891"]);
    expect(parsed.lanWtCertHashes).toEqual([wtHash]);
    expect(parsed.lanWssUrls).toEqual(["wss://mac.tailnet.ts.net/v3"]);
    expect(parsed.relay).toEqual({
      url: "https://relay-vps.f32.io",
      accessKey: "rk_test",
      fallbackUrls: ["https://relay.f32.io"],
    });

    const decodedHash = decodeBase64Url32(wtHash);
    expect(decodedHash.length).toBe(32);
    expect(decodedHash[0]).toBe(2);

    hostKey.free();
  });

  it("computes sha256 and tool diffs", () => {
    expect(sha256Hex(new TextEncoder().encode("abc"))).toBe(
      "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
    );

    const diff = JSON.parse(
      computeToolDiffJson(
        JSON.stringify({
          path: "src/main.rs",
          oldText: 'fn main() {\n    println!("old");\n}\n',
          newText: 'fn main() {\n    println!("new");\n}\n',
        }),
      ),
    ) as { lines: Array<{ lineType: string; text: string }>; unifiedPatch: string };

    expect(diff.lines.some((l) => l.lineType === "deleted" && l.text.includes("old"))).toBe(true);
    expect(diff.lines.some((l) => l.lineType === "added" && l.text.includes("new"))).toBe(true);
    expect(diff.unifiedPatch).toContain("--- a/src/main.rs");
  });

  it("hydrates WasmChatReplica, renders grouped rows, and applies patches", () => {
    const snapshot = {
      sessionId: "chat-1",
      cursor: {
        revision: 1,
        startIndex: 0,
        endIndex: 2,
        totalItems: 2,
      },
      slots: {
        title: "Demo Chat",
        phase: "idle",
        configOptions: [],
        commands: [],
        plan: [],
        pendingPermissions: [],
        usage: null,
        lastError: null,
        supportsImages: true,
      },
      items: [
        {
          kind: "user_message",
          id: "u1",
          turn: 1,
          text: "Hello agent",
          createdAtMs: 1700000000000,
          attachments: [],
          references: [],
        },
        {
          kind: "assistant_message",
          id: "a1",
          turn: 1,
          text: "Hi there!",
          createdAtMs: 1700000001000,
          streaming: false,
        },
      ],
    };

    const replica = WasmChatReplica.fromSnapshotJson(JSON.stringify(snapshot));
    expect(replica.revision()).toBe(1);
    expect(replica.hasOlderItems()).toBe(false);

    const outcome = replica.applyPatchJson(
      JSON.stringify({
        sessionId: "chat-1",
        fromRevision: 1,
        toRevision: 2,
        ops: [{ op: "replace_slot", slot: { key: "title", value: "Updated Title" } }],
      }),
    );
    expect(outcome).toBe("applied");
    expect(replica.revision()).toBe(2);

    const payload = JSON.parse(replica.renderPayloadJson(false, false, null)) as {
      revision: number;
      rows: Array<{ kind: string }>;
      slots: { title: string };
    };

    expect(payload.revision).toBe(2);
    expect(payload.slots.title).toBe("Updated Title");
    expect(payload.rows.map((r) => r.kind)).toEqual(["user", "assistant"]);

    replica.free();
  });
});
