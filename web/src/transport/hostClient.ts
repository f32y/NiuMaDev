import {
  type BlobRef,
  type ClientConnectionState,
  type DialFailureKind,
  type DialRetryDecision,
  type RemoteBinaryTransferMeta,
  type RemoteBlobPutResult,
  type RemoteCatalogCursor,
  type RemoteCommand,
  type RemoteControlMessage,
  type RemoteEvent,
  type RemoteInitialChatAttach,
  type RemoteResumeCursor,
  WS_CLOSE_KEEPALIVE_TIMEOUT,
} from "../protocol/generated";
import type { NetworkPreference, PairedHostRecord } from "../protocol/types";
import { getCachedBlob, putCachedBlob } from "../storage/snapshotCache";
import { webVault } from "../storage/vault";
import {
  WasmConnectionRetryPolicy,
  WasmDeviceKey,
  WasmTransport,
  ensureWasmReady,
  sha256Hex,
} from "../wasm/loader";
import { type HandshakeOutcome, raceDialAndHandshake } from "./happyEyeballs";
import {
  type ByteTransport,
  type HostConnectionState,
  type TransportCloseReason,
  TransportDialError,
  getTransportConstants,
  logDiagnostic,
} from "./types";

function toHostConnectionState(state: ClientConnectionState | null): HostConnectionState | null {
  return state && state.status !== "online" ? state : null;
}

export interface HostClientCallbacks {
  onStateChange: (hostId: string, state: HostConnectionState) => void;
  onSessionResumed?: (hostId: string) => void;
  onHostUpdated: (record: PairedHostRecord) => void;
  onRemoteEvent: (hostId: string, event: RemoteEvent) => void;
}

interface PendingRpc {
  resolve: (data: unknown) => void;
  reject: (err: Error) => void;
  timer: ReturnType<typeof setTimeout>;
}

type InboundStreamEvent =
  | { kind: "data"; bytes: Uint8Array }
  | { kind: "window_update"; creditBytes: number }
  | { kind: "close"; code: number; reason: string }
  | { kind: "control"; bytes: Uint8Array };

interface PendingStream {
  onEvent: (event: InboundStreamEvent) => void;
  onError: (err: Error) => void;
  timer: ReturnType<typeof setTimeout>;
}

const STREAM_CHUNK_BYTES = 32 * 1024;
const STREAM_CLOSE_OK = 0;
const RESUME_MAX_AGE_MS = 44_000;

interface SessionResumeState {
  sessionId: string;
  lastAckedSeq: number;
  disconnectedAt: number | null;
}

interface ActiveSession {
  transport: ByteTransport;
  noise: WasmTransport;
  lastActivityAt: number;
  pingSentAt: number | null;
  keepaliveTimer: ReturnType<typeof setInterval>;
  lanUpgradeTimer?: ReturnType<typeof setInterval>;
}

/**
 * Per-tab independent connection actor for one paired desktop host.
 * Supports lazy connection for hidden restored tabs, multi-tier LAN+Relay Happy Eyeballs,
 * encrypted keepalive, foreground wake probing, and seamless background Relay -> LAN upgrade.
 */
export class WebHostClient {
  readonly hostId: string;
  private readonly deviceKey: WasmDeviceKey;
  private readonly deviceName: string;
  private readonly appVersion: string;
  private readonly callbacks: HostClientCallbacks;

  private state: HostConnectionState = { status: "disconnected" };
  private globalPref: NetworkPreference = "auto";
  private active: ActiveSession | null = null;
  private dialAbort: AbortController | null = null;
  private lastWinningRelayUrl: string | undefined;
  private sessionResume: SessionResumeState | null = null;
  private catalogCursor: RemoteCatalogCursor | undefined;
  private initialAttach: RemoteInitialChatAttach | undefined;
  private reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  private retryPolicy: WasmConnectionRetryPolicy | null = new WasmConnectionRetryPolicy();
  private nextReqSeq = 1;
  private stopped = false;
  private started = false;
  private lanUpgradeInFlight = false;

  private pendingRpcs = new Map<string, PendingRpc>();
  private pendingStreams = new Map<number, PendingStream>();
  private earlyStreams = new Map<number, InboundStreamEvent[]>();

  constructor(
    hostId: string,
    deviceKey: WasmDeviceKey,
    deviceName: string,
    appVersion: string,
    globalPref: NetworkPreference,
    callbacks: HostClientCallbacks,
  ) {
    this.hostId = hostId;
    this.deviceKey = deviceKey;
    this.deviceName = deviceName;
    this.appVersion = appVersion;
    this.globalPref = globalPref;
    this.callbacks = callbacks;
  }

  getState(): HostConnectionState {
    return this.state;
  }

  setCatalogCursor(cursor: RemoteCatalogCursor | undefined): void {
    this.catalogCursor = cursor;
  }

  setInitialAttach(attach: RemoteInitialChatAttach | undefined): void {
    this.initialAttach = attach;
  }

  start(): void {
    if (this.started || this.stopped) return;
    this.started = true;

    // Lazy-connect optimization: if browser restored this tab in the background, wait until focused.
    if (typeof document !== "undefined" && document.visibilityState === "hidden") {
      logDiagnostic("info", "client", `Deferring initial connect for hidden tab (${this.hostId})`);
      return;
    }

    void this.connectLoopStep();
  }

  onVisibilityChange(visible: boolean): void {
    if (this.stopped) return;

    if (!visible) return;

    if (!this.active && !this.dialAbort) {
      this.retryNow();
      return;
    }

    if (this.active) {
      // Probe live socket after wake/background throttling with a fast 2s encrypted ping.
      const session = this.active;
      const idle = Date.now() - session.lastActivityAt;

      if (idle > 10_000 && session.pingSentAt === null) {
        const { wakeupPingTimeoutMs } = getTransportConstants();
        this.sendPing(session);
        setTimeout(() => {
          if (
            this.active === session &&
            session.pingSentAt !== null &&
            Date.now() - session.pingSentAt >= wakeupPingTimeoutMs
          ) {
            logDiagnostic("warn", "client", `Wakeup ping timed out for ${this.hostId}; reconnecting`);
            this.teardownActive({ kind: "keepalive_timeout" });
          }
        }, wakeupPingTimeoutMs + 50);
      }
    }
  }

  onNetworkChanged(): void {
    if (this.stopped) return;

    if (this.active?.transport.path === "relay") {
      void this.tryLanUpgrade();
    } else if (!this.active) {
      this.retryNow();
    }
  }

  setGlobalNetworkPreference(pref: NetworkPreference): void {
    this.globalPref = pref;
    void this.enforcePreference();
  }

  async enforcePreference(): Promise<void> {
    if (this.stopped) return;
    const record = await webVault.getHost(this.hostId);
    const effective = record?.networkPreference ?? this.globalPref;

    if (this.active) {
      const mismatch =
        (effective === "lan_only" && this.active.transport.path === "relay") ||
        (effective === "relay_only" && this.active.transport.path === "lan");

      if (mismatch) {
        this.active.transport.close(1000, "network preference changed");
        this.teardownActive({ kind: "normal" });
      }
    } else if (
      this.state.status === "unreachable" ||
      this.state.status === "offline" ||
      this.state.status === "disconnected"
    ) {
      this.retryNow();
    }
  }

  retryNow(): void {
    if (this.stopped) return;

    if (this.reconnectTimer) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }

    if (!this.active && !this.dialAbort) {
      this.retryPolicy?.resetAttempt();
      void this.connectLoopStep();
    } else if (this.active?.transport.path === "relay") {
      void this.tryLanUpgrade();
    }
  }

  shutdown(): void {
    this.stopped = true;

    if (this.reconnectTimer) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }

    this.dialAbort?.abort();
    this.dialAbort = null;

    if (this.active) {
      const s = this.active;
      this.active = null;
      clearInterval(s.keepaliveTimer);
      if (s.lanUpgradeTimer) clearInterval(s.lanUpgradeTimer);
      s.transport.close(1000, "shutdown");
      s.noise.free();
    }

    this.failAllWaiters("client shut down");
    this.retryPolicy?.free();
    this.retryPolicy = null;
    this.deviceKey.free();
  }

  async request<T = unknown>(command: RemoteCommand | Record<string, unknown>): Promise<T> {
    const session = this.active;

    if (!session) {
      throw new Error("Host is not connected");
    }

    const { rpcTimeoutMs } = getTransportConstants();
    const id = `web-${this.nextReqSeq++}`;
    const message: RemoteControlMessage = {
      kind: "request",
      id,
      command: command as RemoteCommand,
    };

    return new Promise<T>((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pendingRpcs.delete(id);
        reject(new Error("Request timed out"));
      }, rpcTimeoutMs);

      this.pendingRpcs.set(id, {
        resolve: resolve as (data: unknown) => void,
        reject,
        timer,
      });

      this.sendControl(session, message).catch((err) => {
        const entry = this.pendingRpcs.get(id);

        if (entry) {
          clearTimeout(entry.timer);
          this.pendingRpcs.delete(id);
        }

        reject(err instanceof Error ? err : new Error(String(err)));
      });
    });
  }

  async uploadBlob(mediaType: string, bytes: Uint8Array): Promise<BlobRef> {
    await ensureWasmReady();
    const sha256 = sha256Hex(bytes);
    const byteLength = bytes.byteLength;

    const init = await this.request<RemoteBlobPutResult>({
      op: "blob_put_init",
      mediaType,
      byteLength,
      sha256,
    });

    if (init.status === "already_present") {
      return init.blob;
    }

    const session = this.active;

    if (!session) {
      throw new Error("Host disconnected during blob upload");
    }

    const streamId = init.streamId;
    const { rpcTimeoutMs } = getTransportConstants();
    let sendCredit = Math.max(1, init.windowBytes);
    let creditWake: (() => void) | null = null;
    let ackResolve: (() => void) | null = null;
    let ackReject: ((err: Error) => void) | null = null;

    const ackPromise = new Promise<void>((resolve, reject) => {
      ackResolve = resolve;
      ackReject = reject;
    });

    const cleanup = () => {
      const entry = this.pendingStreams.get(streamId);
      if (entry) {
        clearTimeout(entry.timer);
        this.pendingStreams.delete(streamId);
      }
    };

    const failStream = (err: Error) => {
      cleanup();
      creditWake?.();
      creditWake = null;
      ackReject?.(err);
    };

    const timer = setTimeout(() => {
      failStream(new Error("Blob upload timed out"));
    }, rpcTimeoutMs);

    const handleEvent = (ev: InboundStreamEvent) => {
      if (ev.kind === "window_update") {
        sendCredit += ev.creditBytes;
        creditWake?.();
        creditWake = null;
      } else if (ev.kind === "close") {
        cleanup();
        if (ev.code === STREAM_CLOSE_OK) {
          ackResolve?.();
        } else {
          ackReject?.(new Error(ev.reason || `Blob upload rejected (code ${ev.code})`));
        }
      }
    };

    this.pendingStreams.set(streamId, {
      onEvent: handleEvent,
      onError: failStream,
      timer,
    });

    const early = this.earlyStreams.get(streamId);
    if (early) {
      this.earlyStreams.delete(streamId);
      for (const ev of early) handleEvent(ev);
    }

    try {
      let offset = 0;

      while (offset < bytes.byteLength) {
        if (this.active !== session) {
          throw new Error("Host disconnected during blob upload");
        }

        if (sendCredit <= 0) {
          await new Promise<void>((resolve) => {
            creditWake = resolve;
          });
          continue;
        }

        const grant = Math.min(bytes.byteLength - offset, STREAM_CHUNK_BYTES, sendCredit);
        sendCredit -= grant;
        const slice = bytes.subarray(offset, offset + grant);
        const packets = session.noise.encryptStreamData(streamId, slice) as Uint8Array[];

        for (const pkt of packets) {
          await session.transport.sendBinary(pkt);
        }

        offset += grant;
      }

      const closePackets = session.noise.encryptStreamClose(
        streamId,
        STREAM_CLOSE_OK,
        sha256,
      ) as Uint8Array[];

      for (const pkt of closePackets) {
        await session.transport.sendBinary(pkt);
      }

      await ackPromise;
    } catch (err) {
      cleanup();
      throw err;
    }

    await putCachedBlob(sha256, mediaType, bytes);

    return {
      blobId: sha256,
      mediaType,
      byteLength,
    };
  }

  async downloadBlob(blobId: string): Promise<{ bytes: Uint8Array; mediaType: string }> {
    const cached = await getCachedBlob(blobId);

    if (cached) return cached;

    const { bytes, meta } = await this.downloadBinary({ op: "blob_get", blobId });
    await putCachedBlob(blobId, meta.mediaType, bytes);

    return { bytes, mediaType: meta.mediaType };
  }

  async downloadHtmlRender(
    renderId: string,
  ): Promise<{ html: string; title?: string; mediaType: string }> {
    const { bytes, meta } = await this.downloadBinary({ op: "html_render_get", renderId });

    return {
      html: new TextDecoder().decode(bytes),
      title: meta.title,
      mediaType: meta.mediaType,
    };
  }

  private async downloadBinary(
    command: RemoteCommand | Record<string, unknown>,
  ): Promise<{ bytes: Uint8Array; meta: RemoteBinaryTransferMeta }> {
    const meta = await this.request<RemoteBinaryTransferMeta>(command);
    const session = this.active;

    if (!session) {
      throw new Error("Host disconnected during binary download");
    }

    const streamId = meta.streamId;
    const refillThreshold = Math.max(1, Math.floor(meta.windowBytes / 4));
    const chunks: Uint8Array[] = [];
    let totalBytes = 0;
    let pendingRefill = 0;

    const { rpcTimeoutMs } = getTransportConstants();
    const bytes = await new Promise<Uint8Array>((resolve, reject) => {
      const finish = (err?: Error) => {
        const entry = this.pendingStreams.get(streamId);
        if (entry) {
          clearTimeout(entry.timer);
          this.pendingStreams.delete(streamId);
        }

        if (err) {
          reject(err);
          return;
        }

        const out = new Uint8Array(totalBytes);
        let pos = 0;
        for (const chunk of chunks) {
          out.set(chunk, pos);
          pos += chunk.byteLength;
        }
        resolve(out);
      };

      const timer = setTimeout(() => {
        finish(new Error("Binary transfer timed out"));
      }, rpcTimeoutMs);

      const handleEvent = (ev: InboundStreamEvent) => {
        if (ev.kind === "data") {
          chunks.push(ev.bytes);
          totalBytes += ev.bytes.byteLength;
          pendingRefill += ev.bytes.byteLength;

          if (pendingRefill >= refillThreshold && this.active === session) {
            const grant = pendingRefill;
            pendingRefill = 0;

            try {
              const pkts = session.noise.encryptStreamWindowUpdate(streamId, grant) as Uint8Array[];
              for (const pkt of pkts) {
                void session.transport.sendBinary(pkt).catch(() => undefined);
              }
            } catch {
              // Ignore window update encryption errors; stream timeout will recover.
            }
          }
        } else if (ev.kind === "close") {
          if (ev.code === STREAM_CLOSE_OK) {
            finish();
          } else {
            finish(new Error(ev.reason || `Binary download failed (code ${ev.code})`));
          }
        }
      };

      this.pendingStreams.set(streamId, {
        onEvent: handleEvent,
        onError: (err) => finish(err),
        timer,
      });

      const early = this.earlyStreams.get(streamId);
      if (early) {
        this.earlyStreams.delete(streamId);
        for (const ev of early) handleEvent(ev);
      }
    });

    return { bytes, meta };
  }

  private async connectLoopStep(): Promise<void> {
    if (this.stopped || this.active || this.dialAbort) return;

    const record = await webVault.getHost(this.hostId);

    if (!record) {
      this.setState({ status: "disconnected" });
      return;
    }

    const effectivePref = record.networkPreference ?? this.globalPref;
    const allLanAddrs = [...record.manualLanAddresses, ...record.lanAddresses];

    this.setState(this.dialState());

    const abort = new AbortController();
    this.dialAbort = abort;

    try {
      const resume: RemoteResumeCursor | undefined =
        this.sessionResume &&
        this.sessionResume.disconnectedAt !== null &&
        Date.now() - this.sessionResume.disconnectedAt <= RESUME_MAX_AGE_MS
          ? {
              sessionId: this.sessionResume.sessionId,
              lastAckedSeq: this.sessionResume.lastAckedSeq,
            }
          : undefined;

      const outcome = await raceDialAndHandshake({
        hostId: record.hostId,
        hostPublicKeyB64: record.hostPublicKeyB64,
        lanAddresses: allLanAddrs,
        lanWtCertHashes: record.lanWtCertHashes,
        lanWssUrls: record.lanWssUrls,
        relay: record.relay,
        preferredRelayUrl: this.lastWinningRelayUrl,
        preference: effectivePref,
        deviceKey: this.deviceKey,
        deviceName: this.deviceName,
        appVersion: this.appVersion,
        catalogCursor: this.catalogCursor,
        resume,
        initialAttach: this.initialAttach,
        allocateHelloMs: () => webVault.allocateHelloMs(record.hostId),
        signal: abort.signal,
      });

      this.dialAbort = null;

      if (outcome.relayUrl) {
        this.lastWinningRelayUrl = outcome.relayUrl;
      }

      if (this.stopped) {
        outcome.transport.close(1000, "shutdown");
        outcome.noise.free();
        return;
      }

      this.retryPolicy?.onConnected();

      if (outcome.hostHello.resumed) {
        if (this.sessionResume) {
          if (outcome.hostHello.sessionId) {
            this.sessionResume.sessionId = outcome.hostHello.sessionId;
          }
          this.sessionResume.disconnectedAt = null;
        }
      } else {
        this.sessionResume = outcome.hostHello.sessionId
          ? {
              sessionId: outcome.hostHello.sessionId,
              lastAckedSeq: 0,
              disconnectedAt: null,
            }
          : null;
      }

      const updated = await webVault.applyHostHello(record.hostId, outcome.hostHello);

      if (updated) {
        this.callbacks.onHostUpdated(updated);
      }

      this.installActiveSession(outcome);

      if (outcome.hostHello.resumed) {
        this.callbacks.onSessionResumed?.(this.hostId);
      }
    } catch (err) {
      this.dialAbort = null;

      if (this.stopped) return;

      const dialErr =
        err instanceof TransportDialError
          ? err
          : new TransportDialError("transport", String(err));

      const failure: DialFailureKind =
        dialErr.code === "device_revoked"
          ? { kind: "device_revoked" }
          : dialErr.code === "version_mismatch"
            ? { kind: "version_mismatch", hostMajor: dialErr.hostMajor ?? 0 }
            : dialErr.code === "closed_after_preface"
              ? { kind: "closed_after_preface" }
              : dialErr.code === "host_offline"
                ? { kind: "host_offline" }
                : { kind: "unreachable", message: dialErr.message };

      const decision = this.recordDialFailure(failure);
      const nextHostState = toHostConnectionState(decision.nextState);

      if (nextHostState) {
        this.setState(nextHostState);
      }

      if (decision.retryAfterMs !== null) {
        this.scheduleReconnectAfter(decision.retryAfterMs);
      }
    }
  }

  private scheduleReconnectAfter(delayMs: number): void {
    if (this.stopped) return;

    this.reconnectTimer = setTimeout(() => {
      this.reconnectTimer = null;
      void this.connectLoopStep();
    }, delayMs);
  }

  private installActiveSession(outcome: HandshakeOutcome): void {
    const session: ActiveSession = {
      transport: outcome.transport,
      noise: outcome.noise,
      lastActivityAt: Date.now(),
      pingSentAt: null,
      keepaliveTimer: setInterval(() => this.tickKeepalive(session), 2_500),
    };

    if (outcome.transport.path === "relay") {
      const { relayToLanUpgradeIntervalMs } = getTransportConstants();
      session.lanUpgradeTimer = setInterval(() => {
        void this.tryLanUpgrade();
      }, relayToLanUpgradeIntervalMs);
    }

    this.active = session;

    outcome.transport.setHandlers({
      onBinary: (ciphertext) => this.handleInboundCiphertext(session, ciphertext),
      onClose: (reason) => {
        if (this.active === session) {
          this.teardownActive(reason);
        }
      },
    });

    this.setState({
      status: "online",
      path: outcome.transport.path,
      transport: outcome.transport.transportType,
      endpoint: outcome.transport.endpoint,
      rttMs: outcome.rttMs,
    });
  }

  private async tryLanUpgrade(): Promise<void> {
    if (this.stopped || this.lanUpgradeInFlight || this.active?.transport.path !== "relay") {
      return;
    }

    const record = await webVault.getHost(this.hostId);

    if (!record) return;

    const effective = record.networkPreference ?? this.globalPref;
    const allLanAddrs = [...record.manualLanAddresses, ...record.lanAddresses];

    if (effective === "relay_only" || (allLanAddrs.length === 0 && record.lanWssUrls.length === 0)) {
      return;
    }

    this.lanUpgradeInFlight = true;

    try {
      const outcome = await raceDialAndHandshake({
        hostId: record.hostId,
        hostPublicKeyB64: record.hostPublicKeyB64,
        lanAddresses: allLanAddrs,
        lanWtCertHashes: record.lanWtCertHashes,
        lanWssUrls: record.lanWssUrls,
        preference: "lan_only",
        deviceKey: this.deviceKey,
        deviceName: this.deviceName,
        appVersion: this.appVersion,
        allocateHelloMs: () => webVault.allocateHelloMs(record.hostId),
      });

      if (this.stopped || this.active?.transport.path !== "relay") {
        outcome.transport.close(1000, "upgrade superseded");
        outcome.noise.free();
        return;
      }

      const old = this.active;
      clearInterval(old.keepaliveTimer);
      if (old.lanUpgradeTimer) clearInterval(old.lanUpgradeTimer);

      const updated = await webVault.applyHostHello(record.hostId, outcome.hostHello);

      if (updated) {
        this.callbacks.onHostUpdated(updated);
      }

      // Swap seamlessly to the LAN channel before closing the old Relay socket.
      this.installActiveSession(outcome);
      old.transport.close(1000, "upgraded to LAN");
      old.noise.free();
      logDiagnostic("info", "upgrade", `Upgraded ${this.hostId} from Relay to ${outcome.transport.transportType}`);
    } catch {
      // Stay cleanly on Relay until the next periodic or network-change probe.
    } finally {
      this.lanUpgradeInFlight = false;
    }
  }

  private tickKeepalive(session: ActiveSession): void {
    if (this.active !== session) return;

    const { keepaliveIdleMs, keepalivePongTimeoutMs } = getTransportConstants();
    const now = Date.now();

    if (session.pingSentAt !== null) {
      if (now - session.pingSentAt >= keepalivePongTimeoutMs) {
        session.transport.close(WS_CLOSE_KEEPALIVE_TIMEOUT, "keepalive timeout");
        this.teardownActive({ kind: "keepalive_timeout" });
      }

      return;
    }

    if (now - session.lastActivityAt >= keepaliveIdleMs) {
      this.sendPing(session);
    }
  }

  private sendPing(session: ActiveSession): void {
    try {
      const packets = session.noise.encryptPing() as Uint8Array[];
      session.pingSentAt = Date.now();

      for (const pkt of packets) {
        void session.transport.sendBinary(pkt).catch(() => {
          if (this.active === session) {
            this.teardownActive({ kind: "transport", message: "ping send failed" });
          }
        });
      }
    } catch (err) {
      if (this.active === session) {
        this.teardownActive({ kind: "protocol_error", message: String(err) });
      }
    }
  }

  private async sendControl(
    session: ActiveSession,
    message: RemoteControlMessage,
  ): Promise<void> {
    const packets = session.noise.encryptControlJson(JSON.stringify(message)) as Uint8Array[];

    for (const pkt of packets) {
      await session.transport.sendBinary(pkt);
    }
  }

  private handleInboundCiphertext(session: ActiveSession, ciphertext: Uint8Array): void {
    if (this.active !== session) return;

    session.lastActivityAt = Date.now();

    let decoded:
      | null
      | { kind: "control"; json: string }
      | { kind: "ping"; bytes: Uint8Array }
      | { kind: "pong" }
      | { kind: "stream_data"; stream: number; bytes: Uint8Array }
      | { kind: "stream_window_update"; stream: number; creditBytes: number }
      | { kind: "stream_close"; stream: number; code: number; reason: string }
      | { kind: "stream_control"; stream: number; bytes: Uint8Array };

    try {
      decoded = session.noise.decryptFrame(ciphertext, performance.now());
    } catch (err) {
      session.transport.close(1002, "decrypt failed");
      this.teardownActive({ kind: "protocol_error", message: String(err) });
      return;
    }

    if (!decoded) return;

    if (decoded.kind === "ping") {
      try {
        const pongs = session.noise.encryptPong(decoded.bytes) as Uint8Array[];

        for (const pkt of pongs) {
          void session.transport.sendBinary(pkt).catch(() => undefined);
        }
      } catch {
        // Ignore pong encryption error.
      }

      return;
    }

    if (decoded.kind === "pong") {
      session.pingSentAt = null;
      return;
    }

    if (
      decoded.kind === "stream_data" ||
      decoded.kind === "stream_window_update" ||
      decoded.kind === "stream_close" ||
      decoded.kind === "stream_control"
    ) {
      const streamEvent: InboundStreamEvent =
        decoded.kind === "stream_data"
          ? { kind: "data", bytes: decoded.bytes }
          : decoded.kind === "stream_window_update"
            ? { kind: "window_update", creditBytes: decoded.creditBytes }
            : decoded.kind === "stream_close"
              ? { kind: "close", code: decoded.code, reason: decoded.reason }
              : { kind: "control", bytes: decoded.bytes };

      const waiter = this.pendingStreams.get(decoded.stream);

      if (waiter) {
        waiter.onEvent(streamEvent);
      } else if (
        this.earlyStreams.has(decoded.stream) ||
        this.earlyStreams.size < getTransportConstants().earlyBinaryBufferCap
      ) {
        const list = this.earlyStreams.get(decoded.stream) ?? [];
        list.push(streamEvent);
        this.earlyStreams.set(decoded.stream, list);
      }

      return;
    }

    let msg: RemoteControlMessage;

    try {
      msg = JSON.parse(decoded.json) as RemoteControlMessage;
    } catch (err) {
      session.transport.close(1002, "invalid control json");
      this.teardownActive({ kind: "protocol_error", message: String(err) });
      return;
    }

    if (msg.kind === "response") {
      const waiter = this.pendingRpcs.get(msg.id);

      if (waiter) {
        clearTimeout(waiter.timer);
        this.pendingRpcs.delete(msg.id);

        if (msg.result.status === "ok") {
          waiter.resolve(msg.result.data);
        } else {
          waiter.reject(new Error(`${msg.result.error.code}: ${msg.result.error.message}`));
        }
      }
    } else if (msg.kind === "event") {
      if (typeof msg.seq === "number" && this.sessionResume && msg.seq > this.sessionResume.lastAckedSeq) {
        this.sessionResume.lastAckedSeq = msg.seq;
      }

      if (msg.event.type === "host_ready" && msg.event.info.catalogCursor) {
        this.catalogCursor = msg.event.info.catalogCursor;
      } else if (msg.event.type === "host_delta") {
        this.catalogCursor = msg.event.delta.catalogCursor;
      } else if (msg.event.type === "host_renamed") {
        const nextName = msg.event.hostName;
        void webVault
          .updateHost(this.hostId, (rec) => ({ ...rec, hostName: nextName }))
          .then((updated) => {
            if (updated) this.callbacks.onHostUpdated(updated);
          });
      }

      this.callbacks.onRemoteEvent(this.hostId, msg.event);
    }
  }

  private teardownActive(reason: TransportCloseReason): void {
    const session = this.active;

    if (session) {
      this.active = null;
      clearInterval(session.keepaliveTimer);
      if (session.lanUpgradeTimer) clearInterval(session.lanUpgradeTimer);
      session.noise.free();
    }

    this.failAllWaiters(`connection closed (${reason.kind})`);

    if (this.stopped) return;

    if (reason.kind === "device_revoked") {
      this.sessionResume = null;
      const decision = this.recordDialFailure({ kind: "device_revoked" });
      this.setState(toHostConnectionState(decision.nextState) ?? { status: "refused" });
      return;
    }

    if (this.sessionResume) {
      this.sessionResume.disconnectedAt = Date.now();
    }

    if (reason.kind === "version_mismatch") {
      const decision = this.recordDialFailure({
        kind: "version_mismatch",
        hostMajor: reason.hostMajor ?? 0,
      });
      this.setState(
        toHostConnectionState(decision.nextState) ?? {
          status: "version_mismatch",
          hostMajor: reason.hostMajor ?? 0,
        },
      );
      return;
    }

    if (reason.kind === "host_offline") {
      const decision = this.recordDialFailure({ kind: "host_offline" });
      this.setState(toHostConnectionState(decision.nextState) ?? { status: "offline" });
      if (decision.retryAfterMs !== null) {
        this.scheduleReconnectAfter(decision.retryAfterMs);
      }
      return;
    }

    const message =
      reason.kind === "relay_quota_exceeded"
        ? "relay quota exceeded"
        : "message" in reason
          ? reason.message
          : reason.kind;
    const decision = this.recordDialFailure({
      kind: "unreachable",
      message,
    });
    this.setState({ status: "reconnecting" });
    if (decision.retryAfterMs !== null) {
      this.scheduleReconnectAfter(decision.retryAfterMs);
    }
  }

  private dialState(): HostConnectionState {
    if (!this.retryPolicy) return { status: "connecting" };
    const parsed = JSON.parse(this.retryPolicy.dialStateJson()) as ClientConnectionState;
    return toHostConnectionState(parsed) ?? { status: "connecting" };
  }

  private recordDialFailure(failure: DialFailureKind): DialRetryDecision {
    if (!this.retryPolicy) {
      return { nextState: null, retryAfterMs: null, consecutivePrefaceDrops: 0 };
    }
    return JSON.parse(
      this.retryPolicy.recordFailureJson(JSON.stringify(failure)),
    ) as DialRetryDecision;
  }

  private failAllWaiters(reason: string): void {
    for (const [, waiter] of this.pendingRpcs) {
      clearTimeout(waiter.timer);
      waiter.reject(new Error(reason));
    }

    this.pendingRpcs.clear();

    for (const [, waiter] of this.pendingStreams) {
      clearTimeout(waiter.timer);
      waiter.onError(new Error(reason));
    }

    this.pendingStreams.clear();
    this.earlyStreams.clear();
  }

  private setState(next: HostConnectionState): void {
    this.state = next;
    this.callbacks.onStateChange(this.hostId, next);
  }
}
