import {
  type ClientConnectionState,
  type DialErrorKind,
  type RemoteConnectionPath,
  type TransportConstants,
  WS_CLOSE_DEVICE_REVOKED,
  WS_CLOSE_HOST_OFFLINE,
  WS_CLOSE_KEEPALIVE_TIMEOUT,
  WS_CLOSE_PAIRING_FAILED,
  WS_CLOSE_RELAY_QUOTA,
  WS_CLOSE_VERSION_MISMATCH,
  type WsCloseClassification,
} from "../protocol/generated";
import type { TransportType } from "../protocol/types";
import { classifyWsCloseCodeJson, transportConstantsJson } from "../wasm/loader";

export {
  WS_CLOSE_DEVICE_REVOKED,
  WS_CLOSE_HOST_OFFLINE,
  WS_CLOSE_KEEPALIVE_TIMEOUT,
  WS_CLOSE_PAIRING_FAILED,
  WS_CLOSE_RELAY_QUOTA,
  WS_CLOSE_VERSION_MISMATCH,
};

let cachedTransportConstants: TransportConstants | null = null;

export function getTransportConstants(): TransportConstants {
  if (!cachedTransportConstants) {
    cachedTransportConstants = JSON.parse(transportConstantsJson()) as TransportConstants;
  }

  return cachedTransportConstants;
}

export type TransportCloseReason =
  | { kind: "normal" }
  | { kind: "pairing_failed"; message: string }
  | { kind: "device_revoked" }
  | { kind: "host_offline" }
  | { kind: "version_mismatch"; hostMajor?: number }
  | { kind: "keepalive_timeout" }
  | { kind: "relay_quota_exceeded" }
  | { kind: "closed_after_preface" }
  | { kind: "protocol_error"; message: string }
  | { kind: "transport"; message: string };

export class TransportDialError extends Error {
  readonly code: DialErrorKind;
  readonly hostMajor?: number;

  constructor(code: DialErrorKind, message: string, hostMajor?: number) {
    super(message);
    this.code = code;
    this.hostMajor = hostMajor;
  }
}

export type HostConnectionState =
  | Exclude<ClientConnectionState, { status: "online" }>
  | {
      status: "online";
      path: RemoteConnectionPath;
      transport: TransportType;
      endpoint: string;
      rttMs?: number;
    };

/**
 * Uniform binary-message transport abstraction implemented by:
 * - Tier 1: `WebTransportLanTransport` (QUIC + 4-byte LE framing + serverCertificateHashes)
 * - Tier 2/3: `WebSocketByteTransport` (LAN ws:// LNA, Custom LAN wss://)
 * - Tier 4: `RelayWebSocketTransport` (Cloudflare Relay WSS with /v3/ticket)
 */
export interface ByteTransport {
  readonly transportType: TransportType;
  readonly path: RemoteConnectionPath;
  readonly endpoint: string;
  sendBinary(bytes: Uint8Array): Promise<void>;
  recvBinary(timeoutMs?: number): Promise<Uint8Array>;
  close(code?: number, reason?: string): void;
  setHandlers(handlers: {
    onBinary: (bytes: Uint8Array) => void;
    onClose: (reason: TransportCloseReason) => void;
  }): void;
}

export interface DiagnosticEntry {
  id: number;
  atMs: number;
  level: "info" | "warn" | "error";
  scope: string;
  message: string;
}

const MAX_DIAGNOSTIC_ENTRIES = 300;
let nextDiagId = 1;
const diagEntries: DiagnosticEntry[] = [];
const diagListeners = new Set<() => void>();

export function logDiagnostic(
  level: DiagnosticEntry["level"],
  scope: string,
  message: string,
): void {
  diagEntries.push({
    id: nextDiagId++,
    atMs: Date.now(),
    level,
    scope,
    message,
  });

  if (diagEntries.length > MAX_DIAGNOSTIC_ENTRIES) {
    diagEntries.splice(0, diagEntries.length - MAX_DIAGNOSTIC_ENTRIES);
  }

  for (const listener of diagListeners) {
    listener();
  }
}

export function getDiagnosticEntries(): DiagnosticEntry[] {
  return [...diagEntries];
}

export function clearDiagnosticEntries(): void {
  diagEntries.length = 0;

  for (const listener of diagListeners) {
    listener();
  }
}

export function subscribeDiagnostics(listener: () => void): () => void {
  diagListeners.add(listener);

  return () => diagListeners.delete(listener);
}

export function classifyWsClose(
  code: number,
  reason = "",
  afterPreface = false,
): WsCloseClassification {
  return JSON.parse(
    classifyWsCloseCodeJson(code, reason, afterPreface),
  ) as WsCloseClassification;
}

export function classifyWsCloseCode(
  code: number,
  reason: string,
  afterPreface: boolean,
): TransportCloseReason {
  const classified = classifyWsClose(code, reason, afterPreface);

  switch (classified.wsCloseKind) {
    case "normal":
      return afterPreface ? { kind: "closed_after_preface" } : { kind: "normal" };
    case "version_mismatch":
      return { kind: "version_mismatch" };
    case "pairing_failed":
      return {
        kind: "pairing_failed",
        message: reason.trim() || "pairing failed",
      };
    case "device_revoked":
      return { kind: "device_revoked" };
    case "host_offline":
      return { kind: "host_offline" };
    case "keepalive_timeout":
      return { kind: "keepalive_timeout" };
    case "relay_quota_exceeded":
      return { kind: "relay_quota_exceeded" };
    case "transport":
      if (classified.dialErrorKind === "closed_after_preface") {
        return { kind: "closed_after_preface" };
      }

      return {
        kind: "transport",
        message:
          classified.retryFailureKind.kind === "unreachable"
            ? classified.retryFailureKind.message
            : `ws close ${code}${reason ? `: ${reason}` : ""}`,
      };
  }
}

export function closeReasonToDialErrorKind(reason: TransportCloseReason): DialErrorKind {
  switch (reason.kind) {
    case "version_mismatch":
      return "version_mismatch";
    case "device_revoked":
      return "device_revoked";
    case "pairing_failed":
      return "auth";
    case "closed_after_preface":
      return "closed_after_preface";
    case "host_offline":
      return "host_offline";
    case "relay_quota_exceeded":
      return "relay_quota_exceeded";
    case "keepalive_timeout":
      return "timeout";
    default:
      return "transport";
  }
}
