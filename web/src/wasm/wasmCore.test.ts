/// <reference types="node" />
import { readFileSync } from "node:fs";
import { beforeAll, describe, expect, it } from "vitest";
import {
  WasmBackgroundTaskSyncEngine,
  WasmChatReplica,
  WasmChatSyncEngine,
  WasmConnectionRetryPolicy,
  WasmDeviceKey,
  WasmHostCatalogSyncEngine,
  WasmSubagentSyncEngine,
  buildQuestionAnswersJson,
  computeToolDiffJson,
  decodeBase64Url32,
  decryptPushPayloadJson,
  htmlRenderDocumentCsp,
  initSync,
  isClientMcpApprovalOptionId,
  orderRelayUrlsJson,
  parsePairingUri,
  questionFormDefaultsJson,
  questionOtherOptionSentinel,
  sanitizeExternalHttpUrl,
  sealPushPayloadJson,
  sha256Hex,
  validateQuestionAnswersJson,
  wrapHtmlRenderDocument,
} from "./loader";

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

  it("exports all WASM sync engines, retry policy, relay ordering, and checked replica methods", () => {
    expect(typeof WasmChatSyncEngine).toBe("function");
    expect(typeof WasmSubagentSyncEngine).toBe("function");
    expect(typeof WasmBackgroundTaskSyncEngine).toBe("function");
    expect(typeof WasmHostCatalogSyncEngine).toBe("function");
    expect(typeof WasmConnectionRetryPolicy).toBe("function");
    expect(typeof orderRelayUrlsJson).toBe("function");
    expect(typeof WasmChatReplica.fromSubagentSnapshotJson).toBe("function");

    const chat = new WasmChatSyncEngine(80, 80);
    const openEffects = JSON.parse(
      chat.stepJson(
        JSON.stringify({
          kind: "open",
          hostId: "h1",
          chatId: "c1",
          isHibernatedHint: false,
          connState: { status: "online", path: "lan" },
        }),
      ),
    ) as Array<{ kind: string }>;
    expect(openEffects.map((e) => e.kind)).toEqual(["read_chat_cache", "emit_render_state"]);
    expect(chat.isLoading()).toBe(true);
    expect(chat.revision()).toBeUndefined();
    chat.free();

    const sub = new WasmSubagentSyncEngine(80, 80);
    const subEffects = JSON.parse(
      sub.stepJson(
        JSON.stringify({
          kind: "open",
          hostId: "h1",
          chatId: "c1",
          subagentId: "sub-1",
          connState: { status: "online", path: "lan" },
        }),
      ),
    ) as Array<{ kind: string }>;
    expect(subEffects.map((e) => e.kind)).toEqual(["send_rpc", "emit_render_state"]);
    sub.free();

    const bg = new WasmBackgroundTaskSyncEngine();
    const bgEffects = JSON.parse(
      bg.stepJson(
        JSON.stringify({
          kind: "open",
          hostId: "h1",
          chatId: "c1",
          taskId: "t1",
          connState: { status: "online", path: "lan" },
        }),
      ),
    ) as Array<{ kind: string }>;
    expect(bgEffects.map((e) => e.kind)).toEqual(["send_rpc", "emit_render_state"]);
    bg.free();

    const catalog = new WasmHostCatalogSyncEngine();
    const regEffects = JSON.parse(
      catalog.stepJson(JSON.stringify({ kind: "register_host", hostId: "h1" })),
    ) as Array<{ kind: string }>;
    expect(regEffects.map((e) => e.kind)).toEqual(["read_host_cache"]);
    expect(JSON.parse(catalog.mergedFeedJson(JSON.stringify({ h1: "Studio" })))).toEqual([]);
    catalog.free();

    const policy = new WasmConnectionRetryPolicy();
    expect(JSON.parse(policy.dialStateJson())).toEqual({ status: "connecting" });
    const first = JSON.parse(
      policy.recordFailureJson(JSON.stringify({ kind: "closed_after_preface" })),
    ) as { nextState: unknown; retryAfterMs: number | null; consecutivePrefaceDrops: number };
    expect(first).toEqual({ nextState: null, retryAfterMs: 1000, consecutivePrefaceDrops: 1 });
    expect(JSON.parse(policy.dialStateJson())).toEqual({ status: "reconnecting" });
    const second = JSON.parse(
      policy.recordFailureJson(JSON.stringify({ kind: "closed_after_preface" })),
    ) as { nextState: { status: string } | null; retryAfterMs: number | null };
    expect(second.nextState).toEqual({ status: "refused" });
    expect(second.retryAfterMs).toBeNull();
    policy.free();

    const ordered = JSON.parse(
      orderRelayUrlsJson(
        JSON.stringify({
          url: "https://a.test",
          accessKey: "k",
          fallbackUrls: ["https://b.test", "https://a.test"],
        }),
        "https://b.test",
      ),
    ) as string[];
    expect(ordered).toEqual(["https://b.test", "https://a.test"]);
  });

  it("exports URL sanitizer, HTML CSP wrapper, sealed push helpers, and QuestionForm validation", () => {
    expect(sanitizeExternalHttpUrl("  HTTPS://nmd.f32.io/path?a=1 ")).toBe(
      "https://nmd.f32.io/path?a=1",
    );
    expect(sanitizeExternalHttpUrl("javascript:alert(1)")).toBeUndefined();
    expect(sanitizeExternalHttpUrl("https://example.com/a b")).toBeUndefined();

    expect(htmlRenderDocumentCsp()).toContain("connect-src 'none'");
    const wrapped = wrapHtmlRenderDocument("<html><head><title>X</title></head><body>Hi</body></html>");
    expect(wrapped).toContain('http-equiv="Content-Security-Policy"');
    expect(wrapped).toContain("connect-src 'none'");
    expect(wrapHtmlRenderDocument(wrapped)).toBe(wrapped);

    const keyB64 = Buffer.from(new Uint8Array(32).fill(9)).toString("base64");
    const pushPayload = {
      v: 3,
      host: "0123456789abcdef",
      chatId: "chat-99",
      pushType: "turn_finished",
      title: "Done",
      body: "Complete",
      at: 1750000000000,
    };
    const sealed = sealPushPayloadJson(JSON.stringify(pushPayload), keyB64);
    expect(JSON.parse(decryptPushPayloadJson(sealed, keyB64, pushPayload.host))).toEqual(
      pushPayload,
    );

    const sentinel = questionOtherOptionSentinel();
    expect(sentinel).toBe("__nmd_other__");
    expect(isClientMcpApprovalOptionId("__nmd_mcp_allow_session")).toBe(true);
    expect(isClientMcpApprovalOptionId("__nmd_mcp_allow_always")).toBe(true);
    expect(isClientMcpApprovalOptionId("allow_once")).toBe(false);

    const questions = [
      {
        id: "choice",
        prompt: "Pick one",
        inputType: "single_select",
        options: [
          { id: "a", label: "A" },
          { id: "b", label: "B" },
        ],
        required: true,
        allowOther: true,
        minLength: 3,
        defaultValue: "a",
      },
      {
        id: "count",
        prompt: "How many?",
        inputType: "integer",
        options: [],
        required: true,
        allowOther: false,
      },
    ];
    const qJson = JSON.stringify(questions);
    const defaults = JSON.parse(questionFormDefaultsJson(qJson)) as {
      fields: Record<string, unknown>;
    };
    expect(defaults.fields.choice).toEqual({
      kind: "single_select",
      selected: "a",
      otherText: "",
    });

    const staleOtherState = {
      fields: {
        choice: { kind: "single_select", selected: "a", otherText: "stale custom" },
        count: { kind: "integer", value: "3.5" },
      },
    };
    const invalidReport = JSON.parse(
      validateQuestionAnswersJson(qJson, JSON.stringify(staleOtherState)),
    ) as {
      allValid: boolean;
      fields: Record<string, { valid: boolean; error?: { code: string } }>;
    };
    expect(invalidReport.allValid).toBe(false);
    expect(invalidReport.fields.choice.valid).toBe(true);
    expect(invalidReport.fields.count.error?.code).toBe("invalid_integer");

    const builtStale = JSON.parse(
      buildQuestionAnswersJson(
        qJson,
        JSON.stringify({
          fields: {
            choice: { kind: "single_select", selected: "a", otherText: "stale custom" },
            count: { kind: "integer", value: "7" },
          },
        }),
      ),
    ) as Record<string, unknown>;
    expect(builtStale).toEqual({ choice: "a", count: 7 });
  });
});
