import type { RemoteConnectionPath, TransportType } from "../protocol/types";

export const WS_CLOSE_VERSION_MISMATCH = 4400;
export const WS_CLOSE_PAIRING_FAILED = 4401;
export const WS_CLOSE_DEVICE_REVOKED = 4403;
export const WS_CLOSE_HOST_OFFLINE = 4404;
export const WS_CLOSE_KEEPALIVE_TIMEOUT = 4408;

export type TransportCloseReason =
  | { kind: "normal" }
  | { kind: "device_revoked" }
  | { kind: "host_offline" }
  | { kind: "version_mismatch"; hostMajor?: number }
  | { kind: "keepalive_timeout" }
  | { kind: "closed_after_preface" }
  | { kind: "protocol_error"; message: string }
  | { kind: "transport"; message: string };

export class TransportDialError extends Error {
  readonly code:
    | "version_mismatch"
    | "device_revoked"
    | "closed_after_preface"
    | "host_offline"
    | "timeout"
    | "lna_blocked"
    | "mixed_content"
    | "config"
    | "transport";
  readonly hostMajor?: number;

  constructor(
    code: TransportDialError["code"],
    message: string,
    hostMajor?: number,
  ) {
    super(message);
    this.code = code;
    this.hostMajor = hostMajor;
  }
}

export type HostConnectionState =
  | { status: "disconnected" }
  | { status: "connecting" }
  | { status: "reconnecting" }
  | {
      status: "online";
      path: RemoteConnectionPath;
      transport: TransportType;
      endpoint: string;
      rttMs?: number;
    }
  | { status: "offline" }
  | { status: "refused" }
  | { status: "version_mismatch"; hostMajor: number }
  | { status: "unreachable"; message: string };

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

export function classifyWsCloseCode(
  code: number,
  reason: string,
  afterPreface: boolean,
): TransportCloseReason {
  switch (code) {
    case 1000:
    case 1001:
      return { kind: "normal" };
    case WS_CLOSE_DEVICE_REVOKED:
      return { kind: "device_revoked" };
    case WS_CLOSE_HOST_OFFLINE:
      return { kind: "host_offline" };
    case WS_CLOSE_VERSION_MISMATCH:
      return { kind: "version_mismatch" };
    case WS_CLOSE_KEEPALIVE_TIMEOUT:
      return { kind: "keepalive_timeout" };
    default:
      if (afterPreface) {
        return { kind: "closed_after_preface" };
      }

      return { kind: "transport", message: `ws close ${code}${reason ? `: ${reason}` : ""}` };
  }
}
