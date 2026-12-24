import type { RemoteConnectionPath, TransportType } from "../protocol/types";
import {
  type ByteTransport,
  type TransportCloseReason,
  TransportDialError,
  classifyWsCloseCode,
  logDiagnostic,
} from "./types";

/**
 * WebSocket-backed binary transport used by:
 * - Tier 2: Direct LAN `ws://<ip>:<port>/v3` (Chromium Local Network Access / loopback)
 * - Tier 3: Custom LAN `wss://<domain>/v3` (Tailscale Serve / user reverse proxy)
 */
export class WebSocketByteTransport implements ByteTransport {
  readonly transportType: TransportType;
  readonly path: RemoteConnectionPath;
  readonly endpoint: string;

  private readonly ws: WebSocket;
  private recvQueue: Uint8Array[] = [];
  private waiters: Array<{
    resolve: (bytes: Uint8Array) => void;
    reject: (err: Error) => void;
  }> = [];
  private handlers: {
    onBinary: (bytes: Uint8Array) => void;
    onClose: (reason: TransportCloseReason) => void;
  } | null = null;
  private closedReason: TransportCloseReason | null = null;

  constructor(
    ws: WebSocket,
    transportType: TransportType,
    path: RemoteConnectionPath,
    endpoint: string,
  ) {
    this.ws = ws;
    this.transportType = transportType;
    this.path = path;
    this.endpoint = endpoint;
    this.ws.binaryType = "arraybuffer";

    this.ws.onmessage = (event: MessageEvent) => {
      if (event.data instanceof ArrayBuffer) {
        this.dispatchBinary(new Uint8Array(event.data));
      } else {
        this.close(1002, "unexpected text frame");
        this.finishClose({ kind: "protocol_error", message: "unexpected text frame" });
      }
    };

    this.ws.onclose = (event: CloseEvent) => {
      this.finishClose(classifyWsCloseCode(event.code, event.reason, false));
    };

    this.ws.onerror = () => {
      // onclose follows immediately in browser WebSocket implementations.
    };
  }

  static async dialLanWs(
    addr: string,
    timeoutMs: number,
    signal?: AbortSignal,
  ): Promise<WebSocketByteTransport> {
    const endpoint = `ws://${addr}/v3`;

    return WebSocketByteTransport.dialRaw(endpoint, "lan_ws", "lan", undefined, timeoutMs, signal);
  }

  static async dialLanWss(
    rawUrl: string,
    timeoutMs: number,
    signal?: AbortSignal,
  ): Promise<WebSocketByteTransport> {
    const normalized = normalizeWssEndpoint(rawUrl);

    return WebSocketByteTransport.dialRaw(
      normalized,
      "lan_wss",
      "lan",
      undefined,
      timeoutMs,
      signal,
    );
  }

  static async dialRaw(
    endpoint: string,
    transportType: TransportType,
    path: RemoteConnectionPath,
    protocols: string[] | undefined,
    timeoutMs: number,
    signal?: AbortSignal,
  ): Promise<WebSocketByteTransport> {
    if (signal?.aborted) {
      throw new TransportDialError("transport", "dial aborted");
    }

    let ws: WebSocket;

    try {
      ws = protocols ? new WebSocket(endpoint, protocols) : new WebSocket(endpoint);
      ws.binaryType = "arraybuffer";
    } catch (err) {
      const msg = String(err);

      if (msg.includes("SecurityError") || msg.includes("insecure")) {
        throw new TransportDialError("mixed_content", `Blocked by Mixed Content (${endpoint})`);
      }

      throw new TransportDialError("transport", `WebSocket init failed (${endpoint}): ${msg}`);
    }

    await new Promise<void>((resolve, reject) => {
      let settled = false;

      const finish = (err?: Error) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        signal?.removeEventListener("abort", onAbort);
        ws.onopen = null;
        ws.onerror = null;
        ws.onclose = null;

        if (err) {
          try {
            ws.close(1000, "dial failed");
          } catch {
            // Ignore close error.
          }

          reject(err);
        } else {
          resolve();
        }
      };

      const onAbort = () => finish(new TransportDialError("transport", "dial aborted"));

      const timer = setTimeout(() => {
        finish(new TransportDialError("timeout", `WebSocket connect timeout (${endpoint})`));
      }, timeoutMs);

      signal?.addEventListener("abort", onAbort, { once: true });

      ws.onopen = () => finish();
      ws.onerror = () => {
        finish(new TransportDialError("transport", `WebSocket connect error (${endpoint})`));
      };
      ws.onclose = (ev: CloseEvent) => {
        finish(
          new TransportDialError(
            ev.code === 4404 ? "host_offline" : "transport",
            `WebSocket closed during dial (${ev.code})`,
          ),
        );
      };
    });

    logDiagnostic("info", transportType, `Opened WebSocket ${endpoint}`);

    return new WebSocketByteTransport(ws, transportType, path, endpoint);
  }

  setHandlers(handlers: {
    onBinary: (bytes: Uint8Array) => void;
    onClose: (reason: TransportCloseReason) => void;
  }): void {
    this.handlers = handlers;

    while (this.recvQueue.length > 0) {
      const next = this.recvQueue.shift();

      if (next) handlers.onBinary(next);
    }

    if (this.closedReason) {
      handlers.onClose(this.closedReason);
    }
  }

  async sendBinary(bytes: Uint8Array): Promise<void> {
    if (this.closedReason || this.ws.readyState !== WebSocket.OPEN) {
      throw new TransportDialError("transport", "WebSocket is not open");
    }

    const payload =
      bytes.buffer instanceof ArrayBuffer
        ? (bytes as Uint8Array<ArrayBuffer>)
        : new Uint8Array(bytes);

    this.ws.send(payload);
  }

  recvBinary(timeoutMs = 10_000): Promise<Uint8Array> {
    if (this.recvQueue.length > 0) {
      return Promise.resolve(this.recvQueue.shift()!);
    }

    if (this.closedReason) {
      return Promise.reject(
        new TransportDialError(
          this.closedReason.kind === "device_revoked"
            ? "device_revoked"
            : this.closedReason.kind === "host_offline"
              ? "host_offline"
              : "transport",
          `WebSocket closed: ${this.closedReason.kind}`,
        ),
      );
    }

    return new Promise<Uint8Array>((resolve, reject) => {
      const timer = setTimeout(() => {
        const idx = this.waiters.findIndex((w) => w.resolve === wrappedResolve);

        if (idx >= 0) this.waiters.splice(idx, 1);

        reject(new TransportDialError("timeout", "WebSocket read timed out"));
      }, timeoutMs);

      const wrappedResolve = (bytes: Uint8Array) => {
        clearTimeout(timer);
        resolve(bytes);
      };

      const wrappedReject = (err: Error) => {
        clearTimeout(timer);
        reject(err);
      };

      this.waiters.push({ resolve: wrappedResolve, reject: wrappedReject });
    });
  }

  close(code = 1000, reason = "closed"): void {
    if (!this.closedReason) {
      this.finishClose({ kind: "normal" });
    }

    try {
      if (this.ws.readyState === WebSocket.OPEN || this.ws.readyState === WebSocket.CONNECTING) {
        this.ws.close(code, reason);
      }
    } catch {
      // Ignore invalid state close error.
    }
  }

  private dispatchBinary(bytes: Uint8Array): void {
    const waiter = this.waiters.shift();

    if (waiter) {
      waiter.resolve(bytes);
      return;
    }

    if (this.handlers) {
      this.handlers.onBinary(bytes);
      return;
    }

    this.recvQueue.push(bytes);
  }

  private finishClose(reason: TransportCloseReason): void {
    if (this.closedReason) return;

    this.closedReason = reason;

    while (this.waiters.length > 0) {
      const waiter = this.waiters.shift()!;
      waiter.reject(
        new TransportDialError(
          reason.kind === "device_revoked"
            ? "device_revoked"
            : reason.kind === "host_offline"
              ? "host_offline"
              : "transport",
          `WebSocket closed: ${reason.kind}`,
        ),
      );
    }

    this.handlers?.onClose(reason);
  }
}

export function normalizeWssEndpoint(rawUrl: string): string {
  const url = new URL(rawUrl.trim());

  if (url.protocol === "https:") {
    url.protocol = "wss:";
  } else if (url.protocol !== "wss:") {
    throw new TransportDialError("config", `Custom LAN URL must be wss:// or https://`);
  }

  if (url.pathname === "/" || url.pathname === "") {
    url.pathname = "/v3";
  }

  return url.toString();
}
