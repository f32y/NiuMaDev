import { decodeBase64Url32 } from "../wasm/loader";
import {
  type ByteTransport,
  type TransportCloseReason,
  TransportDialError,
  logDiagnostic,
} from "./types";

const MAX_WT_FRAME_BYTES = 65_535 + 1024;

interface WebTransportLike {
  readonly ready: Promise<void>;
  readonly closed: Promise<{ closeCode?: number; reason?: string }>;
  createBidirectionalStream(): Promise<{
    readable: ReadableStream<Uint8Array>;
    writable: WritableStream<Uint8Array>;
  }>;
  close(info?: { closeCode?: number; reason?: string }): void;
}

interface WebTransportCtor {
  new (
    url: string,
    options?: {
      allowPooling?: boolean;
      serverCertificateHashes?: Array<{ algorithm: "sha-256"; value: BufferSource }>;
    },
  ): WebTransportLike;
}

export function isWebTransportSupported(): boolean {
  return typeof (globalThis as { WebTransport?: unknown }).WebTransport === "function";
}

/**
 * Tier 1 LAN transport: HTTP/3 WebTransport over QUIC using W3C `serverCertificateHashes`
 * with 4-byte little-endian length-prefixed binary messages matching `crates/remote/src/lan_wt.rs`.
 */
export class WebTransportLanTransport implements ByteTransport {
  readonly transportType = "lan_wt" as const;
  readonly path = "lan" as const;
  readonly endpoint: string;

  private readonly wt: WebTransportLike;
  private readonly writer: WritableStreamDefaultWriter<Uint8Array>;
  private readonly reader: ReadableStreamDefaultReader<Uint8Array>;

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
  private writeChain: Promise<void> = Promise.resolve();

  private constructor(
    endpoint: string,
    wt: WebTransportLike,
    writer: WritableStreamDefaultWriter<Uint8Array>,
    reader: ReadableStreamDefaultReader<Uint8Array>,
  ) {
    this.endpoint = endpoint;
    this.wt = wt;
    this.writer = writer;
    this.reader = reader;

    void this.pumpReads();
    void this.watchSessionClose();
  }

  static async dial(
    addr: string,
    certHashesB64Url: string[],
    timeoutMs: number,
    signal?: AbortSignal,
  ): Promise<WebTransportLanTransport> {
    const Ctor = (globalThis as { WebTransport?: WebTransportCtor }).WebTransport;

    if (!Ctor) {
      throw new TransportDialError("transport", "WebTransport API unavailable");
    }

    if (certHashesB64Url.length === 0) {
      throw new TransportDialError("config", "No WebTransport certificate hash available");
    }

    const hashes = certHashesB64Url
      .map((raw) => {
        try {
          const bytes = decodeBase64Url32(raw);

          return { algorithm: "sha-256" as const, value: bytes as BufferSource };
        } catch {
          return null;
        }
      })
      .filter((entry): entry is NonNullable<typeof entry> => entry !== null);

    if (hashes.length === 0) {
      throw new TransportDialError("config", "Invalid WebTransport certificate hash");
    }

    const endpoint = `https://${addr}/v3`;
    let wt: WebTransportLike;

    try {
      wt = new Ctor(endpoint, {
        allowPooling: false,
        serverCertificateHashes: hashes,
      });
    } catch (err) {
      throw new TransportDialError("transport", `WebTransport init failed: ${String(err)}`);
    }

    const onAbort = () => {
      try {
        wt.close({ closeCode: 1000, reason: "aborted" });
      } catch {
        // Ignore close error on abort.
      }
    };

    if (signal?.aborted) {
      onAbort();
      throw new TransportDialError("transport", "dial aborted");
    }

    signal?.addEventListener("abort", onAbort, { once: true });

    let timer: ReturnType<typeof setTimeout> | undefined;

    try {
      await Promise.race([
        wt.ready,
        new Promise<never>((_, reject) => {
          timer = setTimeout(() => {
            onAbort();
            reject(new TransportDialError("timeout", `WebTransport timeout (${endpoint})`));
          }, timeoutMs);
        }),
      ]);

      const bidi = await wt.createBidirectionalStream();
      const writer = bidi.writable.getWriter();
      const reader = bidi.readable.getReader();

      logDiagnostic("info", "lan_wt", `Connected via WebTransport ${endpoint}`);

      return new WebTransportLanTransport(endpoint, wt, writer, reader);
    } catch (err) {
      onAbort();

      if (err instanceof TransportDialError) throw err;

      throw new TransportDialError("transport", `WebTransport connect failed (${endpoint}): ${String(err)}`);
    } finally {
      if (timer) clearTimeout(timer);
      signal?.removeEventListener("abort", onAbort);
    }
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

  sendBinary(bytes: Uint8Array): Promise<void> {
    if (this.closedReason) {
      return Promise.reject(new TransportDialError("transport", "WebTransport already closed"));
    }

    if (bytes.byteLength > MAX_WT_FRAME_BYTES) {
      return Promise.reject(new TransportDialError("transport", "WebTransport frame too large"));
    }

    const framed = new Uint8Array(4 + bytes.byteLength);
    new DataView(framed.buffer).setUint32(0, bytes.byteLength, true);
    framed.set(bytes, 4);

    // Serialize stream writes strictly FIFO so Noise nonces never reorder.
    const next = this.writeChain.then(() => this.writer.write(framed));
    this.writeChain = next.catch(() => undefined);

    return next;
  }

  recvBinary(timeoutMs = 10_000): Promise<Uint8Array> {
    if (this.recvQueue.length > 0) {
      return Promise.resolve(this.recvQueue.shift()!);
    }

    if (this.closedReason) {
      return Promise.reject(
        new TransportDialError("transport", `WebTransport closed: ${this.closedReason.kind}`),
      );
    }

    return new Promise<Uint8Array>((resolve, reject) => {
      const timer = setTimeout(() => {
        const idx = this.waiters.findIndex((w) => w.resolve === wrappedResolve);

        if (idx >= 0) this.waiters.splice(idx, 1);

        reject(new TransportDialError("timeout", "WebTransport read timed out"));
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
      void this.writer.close().catch(() => undefined);
      this.wt.close({ closeCode: code, reason });
    } catch {
      // Ignore close error.
    }
  }

  private async watchSessionClose(): Promise<void> {
    try {
      const info = await this.wt.closed;
      const code = info?.closeCode ?? 1000;

      if (code === 4403) {
        this.finishClose({ kind: "device_revoked" });
      } else if (code === 4400) {
        this.finishClose({ kind: "version_mismatch" });
      } else if (code === 4408) {
        this.finishClose({ kind: "keepalive_timeout" });
      } else if (code === 1000) {
        this.finishClose({ kind: "normal" });
      } else {
        this.finishClose({
          kind: "transport",
          message: `WebTransport closed (${code}${info?.reason ? `: ${info.reason}` : ""})`,
        });
      }
    } catch (err) {
      this.finishClose({ kind: "transport", message: String(err) });
    }
  }

  private async pumpReads(): Promise<void> {
    let stash = new Uint8Array(0);

    const readExact = async (count: number): Promise<Uint8Array | null> => {
      while (stash.byteLength < count) {
        const { value, done } = await this.reader.read();

        if (done || !value) {
          return null;
        }

        const merged = new Uint8Array(stash.byteLength + value.byteLength);
        merged.set(stash, 0);
        merged.set(value, stash.byteLength);
        stash = merged;
      }

      const out = stash.slice(0, count);
      stash = stash.slice(count);

      return out;
    };

    try {
      while (!this.closedReason) {
        const lenBytes = await readExact(4);

        if (!lenBytes) {
          this.finishClose({ kind: "transport", message: "WebTransport stream ended" });
          return;
        }

        const len = new DataView(lenBytes.buffer, lenBytes.byteOffset, 4).getUint32(0, true);

        if (len > MAX_WT_FRAME_BYTES) {
          this.close(1009, "frame too large");
          this.finishClose({ kind: "protocol_error", message: `Oversized WT frame (${len})` });
          return;
        }

        const payload = await readExact(len);

        if (!payload) {
          this.finishClose({ kind: "transport", message: "WebTransport stream truncated" });
          return;
        }

        this.dispatchBinary(payload);
      }
    } catch (err) {
      this.finishClose({ kind: "transport", message: String(err) });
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
          reason.kind === "device_revoked" ? "device_revoked" : "transport",
          `WebTransport closed: ${reason.kind}`,
        ),
      );
    }

    this.handlers?.onClose(reason);
  }
}
