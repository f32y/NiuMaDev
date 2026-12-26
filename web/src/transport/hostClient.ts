import type {
  BlobRef,
  NetworkPreference,
  PairedHostRecord,
  RemoteBinaryTransferMeta,
  RemoteBlobPutResult,
  RemoteCommand,
  RemoteControlMessage,
  RemoteEvent,
} from "../protocol/types";
import { getCachedBlob, putCachedBlob } from "../storage/snapshotCache";
import { webVault } from "../storage/vault";
import {
  WasmDeviceKey,
  WasmTransport,
  ensureWasmReady,
  sha256Hex,
} from "../wasm/loader";
import * as wasmModule from "../wasm/loader";
import { type HandshakeOutcome, raceDialAndHandshake } from "./happyEyeballs";
import {
  type ByteTransport,
  type HostConnectionState,
  type TransportCloseReason,
  TransportDialError,
  logDiagnostic,
} from "./types";

const KEEPALIVE_IDLE_MS = 25_000;
const KEEPALIVE_PONG_TIMEOUT_MS = 5_000;
const WAKEUP_PING_TIMEOUT_MS = 2_000;
const RPC_TIMEOUT_MS = 20_000;
const LAN_UPGRADE_INTERVAL_MS = 120_000;
const BACKOFF_MS = [1_000, 2_000, 4_000, 8_000, 15_000, 30_000];
const OFFLINE_BACKOFF_MS = [15_000, 20_000, 30_000];
const PREFACE_DROP_REFUSED_THRESHOLD = 2;

type DialFailureKind =
  | { kind: "device_revoked" }
  | { kind: "version_mismatch"; hostMajor: number }
  | { kind: "closed_after_preface" }
  | { kind: "host_offline" }
  | { kind: "unreachable"; message: string };

interface DialRetryDecision {
  nextState: HostConnectionState | null;
  retryAfterMs: number | null;
  consecutivePrefaceDrops: number;
}

interface WasmRetryPolicyHandle {
  dialStateJson(): string;
  onConnected(): void;
  resetAttempt(): void;
  recordFailureJson(failureJson: string): string;
  free(): void;
}

interface WasmPolicyNamespace {
  WasmConnectionRetryPolicy?: new () => WasmRetryPolicyHandle;
}

class ClientRetryPolicy {
  private wasmPolicy: WasmRetryPolicyHandle | null = null;
  private attempt = 0;
  private consecutivePrefaceDrops = 0;

  private ensureWasmPolicy(): WasmRetryPolicyHandle | null {
    if (this.wasmPolicy) return this.wasmPolicy;
    let ctor: WasmPolicyNamespace["WasmConnectionRetryPolicy"];
    try {
      ctor = (wasmModule as unknown as WasmPolicyNamespace).WasmConnectionRetryPolicy;
    } catch {
      ctor = undefined;
    }
    if (typeof ctor === "function") {
      try {
        this.wasmPolicy = new ctor();
      } catch {
        this.wasmPolicy = null;
      }
    }
    return this.wasmPolicy;
  }

  dialState(): HostConnectionState {
    const wasm = this.ensureWasmPolicy();
    if (wasm) {
      return JSON.parse(wasm.dialStateJson()) as HostConnectionState;
    }
    return this.attempt === 0 ? { status: "connecting" } : { status: "reconnecting" };
  }

  onConnected(): void {
    this.attempt = 0;
    this.consecutivePrefaceDrops = 0;
    this.wasmPolicy?.onConnected();
  }

  resetAttempt(): void {
    this.attempt = 0;
    this.wasmPolicy?.resetAttempt();
  }

  recordFailure(failure: DialFailureKind): DialRetryDecision {
    const wasm = this.ensureWasmPolicy();
    if (wasm) {
      return JSON.parse(wasm.recordFailureJson(JSON.stringify(failure))) as DialRetryDecision;
    }

    let nextState: HostConnectionState | null = null;
    let retryAfterMs: number | null = null;

    switch (failure.kind) {
      case "device_revoked":
        nextState = { status: "refused" };
        break;
      case "version_mismatch":
        nextState = { status: "version_mismatch", hostMajor: failure.hostMajor };
        break;
      case "closed_after_preface":
        this.consecutivePrefaceDrops += 1;
        if (this.consecutivePrefaceDrops >= PREFACE_DROP_REFUSED_THRESHOLD) {
          this.consecutivePrefaceDrops = 0;
          nextState = { status: "refused" };
        } else {
          retryAfterMs = BACKOFF_MS[Math.min(this.attempt, BACKOFF_MS.length - 1)];
        }
        break;
      case "host_offline":
        this.consecutivePrefaceDrops = 0;
        nextState = { status: "offline" };
        retryAfterMs = OFFLINE_BACKOFF_MS[Math.min(this.attempt, OFFLINE_BACKOFF_MS.length - 1)];
        break;
      case "unreachable":
        this.consecutivePrefaceDrops = 0;
        nextState = { status: "unreachable", message: failure.message };
        retryAfterMs = BACKOFF_MS[Math.min(this.attempt, BACKOFF_MS.length - 1)];
        break;
    }

    const consecutivePrefaceDrops = this.consecutivePrefaceDrops;
    this.attempt = retryAfterMs === null ? 0 : this.attempt + 1;

    return { nextState, retryAfterMs, consecutivePrefaceDrops };
  }

  free(): void {
    this.wasmPolicy?.free();
    this.wasmPolicy = null;
  }
}

export interface HostClientCallbacks {
  onStateChange: (hostId: string, state: HostConnectionState) => void;
  onHostUpdated: (record: PairedHostRecord) => void;
  onRemoteEvent: (hostId: string, event: RemoteEvent) => void;
}

interface PendingRpc {
  resolve: (data: unknown) => void;
  reject: (err: Error) => void;
  timer: ReturnType<typeof setTimeout>;
}

interface PendingBinary {
  resolve: (bytes: Uint8Array) => void;
  reject: (err: Error) => void;
  timer: ReturnType<typeof setTimeout>;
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
  private reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  private readonly retryPolicy = new ClientRetryPolicy();
  private nextReqSeq = 1;
  private stopped = false;
  private started = false;
  private lanUpgradeInFlight = false;

  private pendingRpcs = new Map<string, PendingRpc>();
  private pendingBinaries = new Map<number, PendingBinary>();
  private earlyBinaries = new Map<number, Uint8Array>();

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
        this.sendPing(session);
        setTimeout(() => {
          if (
            this.active === session &&
            session.pingSentAt !== null &&
            Date.now() - session.pingSentAt >= WAKEUP_PING_TIMEOUT_MS
          ) {
            logDiagnostic("warn", "client", `Wakeup ping timed out for ${this.hostId}; reconnecting`);
            this.teardownActive({ kind: "keepalive_timeout" });
          }
        }, WAKEUP_PING_TIMEOUT_MS + 50);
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
      this.retryPolicy.resetAttempt();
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
    this.retryPolicy.free();
    this.deviceKey.free();
  }

  async request<T = unknown>(command: Record<string, unknown>): Promise<T> {
    const session = this.active;

    if (!session) {
      throw new Error("Host is not connected");
    }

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
      }, RPC_TIMEOUT_MS);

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

    const packets = session.noise.encryptBinaryTransfer(init.transferId, bytes) as Uint8Array[];

    for (const pkt of packets) {
      await session.transport.sendBinary(pkt);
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
    command: Record<string, unknown>,
  ): Promise<{ bytes: Uint8Array; meta: RemoteBinaryTransferMeta }> {
    const meta = await this.request<RemoteBinaryTransferMeta>(command);
    const early = this.earlyBinaries.get(meta.transferId);

    if (early) {
      this.earlyBinaries.delete(meta.transferId);

      return { bytes: early, meta };
    }

    const bytes = await new Promise<Uint8Array>((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pendingBinaries.delete(meta.transferId);
        reject(new Error("Binary transfer timed out"));
      }, RPC_TIMEOUT_MS);

      this.pendingBinaries.set(meta.transferId, { resolve, reject, timer });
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

    this.setState(this.retryPolicy.dialState());

    const abort = new AbortController();
    this.dialAbort = abort;

    try {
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

      this.retryPolicy.onConnected();

      const updated = await webVault.applyHostHello(record.hostId, outcome.hostHello);

      if (updated) {
        this.callbacks.onHostUpdated(updated);
      }

      this.installActiveSession(outcome);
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

      const decision = this.retryPolicy.recordFailure(failure);

      if (decision.nextState) {
        this.setState(decision.nextState);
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
      session.lanUpgradeTimer = setInterval(() => {
        void this.tryLanUpgrade();
      }, LAN_UPGRADE_INTERVAL_MS);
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

    const now = Date.now();

    if (session.pingSentAt !== null) {
      if (now - session.pingSentAt >= KEEPALIVE_PONG_TIMEOUT_MS) {
        session.transport.close(4408, "keepalive timeout");
        this.teardownActive({ kind: "keepalive_timeout" });
      }

      return;
    }

    if (now - session.lastActivityAt >= KEEPALIVE_IDLE_MS) {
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
      | { kind: "binary"; transferId: number; bytes: Uint8Array };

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

    if (decoded.kind === "binary") {
      const waiter = this.pendingBinaries.get(decoded.transferId);

      if (waiter) {
        clearTimeout(waiter.timer);
        this.pendingBinaries.delete(decoded.transferId);
        waiter.resolve(decoded.bytes);
      } else if (this.earlyBinaries.size < 16) {
        this.earlyBinaries.set(decoded.transferId, decoded.bytes);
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
      if (msg.event.type === "host_renamed") {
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
      this.setState({ status: "refused" });
      return;
    }

    if (reason.kind === "version_mismatch") {
      this.setState({ status: "version_mismatch", hostMajor: reason.hostMajor ?? 0 });
      return;
    }

    if (reason.kind === "host_offline") {
      const decision = this.retryPolicy.recordFailure({ kind: "host_offline" });
      this.setState(decision.nextState ?? { status: "offline" });
      if (decision.retryAfterMs !== null) {
        this.scheduleReconnectAfter(decision.retryAfterMs);
      }
      return;
    }

    const decision = this.retryPolicy.recordFailure({
      kind: "unreachable",
      message: reason.kind,
    });
    this.setState({ status: "reconnecting" });
    if (decision.retryAfterMs !== null) {
      this.scheduleReconnectAfter(decision.retryAfterMs);
    }
  }

  private failAllWaiters(reason: string): void {
    for (const [, waiter] of this.pendingRpcs) {
      clearTimeout(waiter.timer);
      waiter.reject(new Error(reason));
    }

    this.pendingRpcs.clear();

    for (const [, waiter] of this.pendingBinaries) {
      clearTimeout(waiter.timer);
      waiter.reject(new Error(reason));
    }

    this.pendingBinaries.clear();
    this.earlyBinaries.clear();
  }

  private setState(next: HostConnectionState): void {
    this.state = next;
    this.callbacks.onStateChange(this.hostId, next);
  }
}
