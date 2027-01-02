import {
  type NetworkPreference,
  type PairingUriDto,
  REMOTE_PROTOCOL_MAJOR,
  type RemoteCatalogCursor,
  type RemoteClientHello,
  type RemoteHostHello,
  type RemoteInitialChatAttach,
  type RemoteRelayHint,
  type RemoteResumeCursor,
} from "../protocol/types";
import {
  WasmDeviceKey,
  WasmHandshake,
  WasmTransport,
  dialErrorPriority,
  ensureWasmReady,
  orderRelayUrlsJson,
} from "../wasm/loader";
import { WebSocketByteTransport } from "./lanWebSocket";
import { WebTransportLanTransport, isWebTransportSupported } from "./lanWebTransport";
import { dialRelayTransport, fetchRelayTicket } from "./relayWebSocket";
import { bytesToBase64Url } from "./webPush";
import {
  type ByteTransport,
  TransportDialError,
  getTransportConstants,
  logDiagnostic,
} from "./types";

export type LocalNetworkPermissionState = "granted" | "prompt" | "denied" | "unsupported";

export async function queryLocalNetworkPermission(): Promise<LocalNetworkPermissionState> {
  if (!navigator.permissions?.query) return "unsupported";

  try {
    const status = await navigator.permissions.query({
      name: "local-network" as PermissionName,
    });

    if (status.state === "granted" || status.state === "prompt" || status.state === "denied") {
      return status.state;
    }

    return "unsupported";
  } catch {
    return "unsupported";
  }
}

export interface HandshakeOutcome {
  transport: ByteTransport;
  noise: WasmTransport;
  hostHello: RemoteHostHello;
  rttMs: number;
  relayUrl?: string;
}

export interface RaceDialOptions {
  hostId: string;
  hostPublicKeyB64: string;
  pskB64?: string;
  lanAddresses: string[];
  lanWtCertHashes: string[];
  lanWssUrls: string[];
  relay?: RemoteRelayHint;
  preferredRelayUrl?: string;
  preference: NetworkPreference;
  deviceKey: WasmDeviceKey;
  deviceName: string;
  appVersion: string;
  catalogCursor?: RemoteCatalogCursor;
  resume?: RemoteResumeCursor;
  initialAttach?: RemoteInitialChatAttach;
  allocateHelloMs: () => Promise<number>;
  signal?: AbortSignal;
}

export function orderRelayUrls(relay: RemoteRelayHint, preferredRelayUrl?: string): string[] {
  return JSON.parse(orderRelayUrlsJson(JSON.stringify(relay), preferredRelayUrl)) as string[];
}

/**
 * Serializes only the brief 1-RTT Noise handshake per host across sibling browser tabs
 * so monotonically allocated `hello_ms` values always arrive at Desktop in strict order.
 */
async function withHostHandshakeLock<T>(hostId: string, task: () => Promise<T>): Promise<T> {
  if (typeof navigator !== "undefined" && navigator.locks?.request) {
    return navigator.locks.request(`nmd-hs:${hostId}`, task);
  }

  return task();
}

async function finishNoiseHandshake(
  transport: ByteTransport,
  hs: WasmHandshake,
  initPacket: Uint8Array,
  alreadyForwarded: boolean,
  startedAt: number,
): Promise<HandshakeOutcome> {
  const { handshakeTimeoutMs } = getTransportConstants();

  try {
    if (!alreadyForwarded) {
      await transport.sendBinary(initPacket);
    }

    let msg2: Uint8Array;

    try {
      msg2 = await transport.recvBinary(handshakeTimeoutMs);
    } catch (err) {
      if (
        err instanceof TransportDialError &&
        (err.code === "device_revoked" ||
          err.code === "version_mismatch" ||
          err.code === "auth" ||
          err.code === "relay_quota_exceeded")
      ) {
        throw err;
      }

      throw new TransportDialError("closed_after_preface", "Host closed after v4 handshake init");
    }

    let result;

    try {
      result = hs.finish(msg2);
    } catch (err) {
      const text = String(err);

      if (text.startsWith("version_mismatch:")) {
        const major = Number(text.split(":")[1] ?? 0);
        throw new TransportDialError("version_mismatch", `Host protocol v${major}`, major);
      }

      throw new TransportDialError("transport", text);
    }

    const hostHello = JSON.parse(result.hostHelloJson()) as RemoteHostHello;
    const noise = result.takeTransport();
    result.free();

    return {
      transport,
      noise,
      hostHello,
      rttMs: Math.max(1, Math.round(performance.now() - startedAt)),
    };
  } catch (err) {
    transport.close(1000, "handshake failed");

    if (err instanceof TransportDialError) throw err;

    throw new TransportDialError("transport", String(err));
  } finally {
    hs.free();
  }
}

async function runNoiseHandshake(
  transport: ByteTransport,
  deviceKey: WasmDeviceKey,
  hostPublicKeyB64: string,
  pskB64: string | undefined,
  clientHello: RemoteClientHello,
): Promise<HandshakeOutcome> {
  await ensureWasmReady();

  const startedAt = performance.now();
  const hs = pskB64
    ? WasmHandshake.newPairing(deviceKey, hostPublicKeyB64, pskB64)
    : WasmHandshake.newChannel(deviceKey, hostPublicKeyB64);

  let initPacket: Uint8Array;
  try {
    initPacket = hs.buildInitPacket(JSON.stringify(clientHello));
  } catch (err) {
    hs.free();
    transport.close(1000, "handshake init failed");
    throw new TransportDialError("transport", String(err));
  }

  return finishNoiseHandshake(transport, hs, initPacket, false, startedAt);
}

export function pickHigherPriorityError(
  current: TransportDialError | null,
  candidate: TransportDialError,
): TransportDialError {
  if (!current || dialErrorPriority(candidate.code) > dialErrorPriority(current.code)) {
    return candidate;
  }

  return current;
}

/**
 * Multi-tier Browser Happy Eyeballs dialer:
 * - t = 0ms: race Tier 3 (Custom LAN WSS) + Tier 1 (LAN WebTransport QUIC) + Tier 2 (LAN WS / LNA)
 * - t = 150ms: opportunistically prefetch 30s Relay ticket from edge if Relay is eligible
 * - t = 300ms (or once all LAN candidates fail): race Tier 4 (Cloudflare Relay WSS)
 * First candidate to finish Noise IK/IKpsk1 handshake wins; all losers abort cleanly.
 */
export async function raceDialAndHandshake(options: RaceDialOptions): Promise<HandshakeOutcome> {
  await ensureWasmReady();

  const transportConstants = getTransportConstants();
  const uniqueLanAddrs = [...new Set(options.lanAddresses.map((s) => s.trim()).filter(Boolean))];
  const uniqueWssUrls = [...new Set(options.lanWssUrls.map((s) => s.trim()).filter(Boolean))];

  const lanEligible =
    options.preference !== "relay_only" && (uniqueLanAddrs.length > 0 || uniqueWssUrls.length > 0);
  const relayCandidates =
    options.preference !== "lan_only" && options.relay
      ? orderRelayUrls(options.relay, options.preferredRelayUrl)
      : [];
  const relayEligible = relayCandidates.length > 0 && Boolean(options.relay);

  if (!lanEligible && !relayEligible) {
    throw new TransportDialError(
      "config",
      "No eligible LAN or Relay endpoints for current network mode",
    );
  }

  return withHostHandshakeLock(options.hostId, async () => {
    const helloMs = await options.allocateHelloMs();
    const clientHello: RemoteClientHello = {
      deviceName: options.deviceName,
      platform: "web",
      appVersion: options.appVersion,
      protocolVersion: REMOTE_PROTOCOL_MAJOR,
      helloMs,
      ...(options.catalogCursor ? { catalogCursor: options.catalogCursor } : {}),
      ...(options.resume ? { resume: options.resume } : {}),
      ...(options.initialAttach ? { initialAttach: options.initialAttach } : {}),
    };

    const raceController = new AbortController();
    const forwardAbort = () => raceController.abort();

    if (options.signal?.aborted) {
      throw new TransportDialError("transport", "dial aborted");
    }

    options.signal?.addEventListener("abort", forwardAbort, { once: true });

    const lanFactories: Array<() => Promise<ByteTransport>> = [];

    if (lanEligible) {
      // Tier 3: Custom LAN WSS (works across all browsers & UDP-blocked networks)
      for (const wssUrl of uniqueWssUrls) {
        lanFactories.push(() =>
          WebSocketByteTransport.dialLanWss(
            wssUrl,
            transportConstants.lanDialTimeoutMs,
            raceController.signal,
          ),
        );
      }

      // Tier 1: LAN WebTransport QUIC with W3C serverCertificateHashes (Chrome/Firefox/Safari 26.4+)
      if (isWebTransportSupported() && options.lanWtCertHashes.length > 0) {
        for (const addr of uniqueLanAddrs) {
          lanFactories.push(() =>
            WebTransportLanTransport.dial(
              addr,
              options.lanWtCertHashes,
              transportConstants.lanDialTimeoutMs,
              raceController.signal,
            ),
          );
        }
      }

      // Tier 2: Direct LAN ws:// (Chromium Local Network Access + loopback; silently skips on Firefox/Safari)
      for (const addr of uniqueLanAddrs) {
        lanFactories.push(() =>
          WebSocketByteTransport.dialLanWs(
            addr,
            transportConstants.lanDialTimeoutMs,
            raceController.signal,
          ),
        );
      }
    }

    let settled = false;
    let pendingCount = 0;
    let nextRelayIdx = 0;
    let bestError: TransportDialError | null = null;
    let prefetchTimer: ReturnType<typeof setTimeout> | undefined;
    let relayTimer: ReturnType<typeof setTimeout> | undefined;
    let staggerTimer: ReturnType<typeof setTimeout> | undefined;

    return new Promise<HandshakeOutcome>((resolve, reject) => {
      const cleanup = () => {
        if (prefetchTimer) clearTimeout(prefetchTimer);
        if (relayTimer) clearTimeout(relayTimer);
        if (staggerTimer) clearTimeout(staggerTimer);
        options.signal?.removeEventListener("abort", forwardAbort);
      };

      const failIfExhausted = () => {
        if (settled) return;

        if (pendingCount === 0) {
          if (relayEligible && nextRelayIdx < relayCandidates.length) {
            launchNextRelay();
            return;
          }

          settled = true;
          cleanup();
          raceController.abort();
          reject(
            bestError ??
              new TransportDialError("transport", "All LAN and Relay connection attempts failed"),
          );
        }
      };

      const launchCandidate = (
        runCandidate: () => Promise<HandshakeOutcome>,
        relayUrl?: string,
      ) => {
        if (settled) return;
        pendingCount += 1;

        void (async () => {
          try {
            const outcome = await runCandidate();

            if (settled) {
              outcome.transport.close(1000, "race lost");
              outcome.noise.free();
              return;
            }

            settled = true;
            cleanup();
            raceController.abort();
            logDiagnostic(
              "info",
              "dial",
              `Connected to ${options.hostId} via ${outcome.transport.transportType}${relayUrl ? ` (${relayUrl})` : ""} (${outcome.rttMs}ms)`,
            );
            resolve({
              ...outcome,
              relayUrl,
            });
          } catch (err) {
            if (!settled) {
              const dialErr =
                err instanceof TransportDialError
                  ? err
                  : new TransportDialError("transport", String(err));

              bestError = pickHigherPriorityError(bestError, dialErr);
              logDiagnostic("warn", "dial", `Candidate failed: ${dialErr.message}`);

              // Fail over immediately to the next relay candidate without waiting for the stagger timer.
              if (relayUrl && nextRelayIdx < relayCandidates.length) {
                launchNextRelay();
              }
            }
          } finally {
            pendingCount -= 1;
            failIfExhausted();
          }
        })();
      };

      const launchNextRelay = () => {
        if (settled || !options.relay || nextRelayIdx >= relayCandidates.length) return;

        if (staggerTimer) {
          clearTimeout(staggerTimer);
          staggerTimer = undefined;
        }

        const relayUrl = relayCandidates[nextRelayIdx];
        nextRelayIdx += 1;

        const hint: RemoteRelayHint = {
          url: relayUrl,
          accessKey: options.relay.accessKey,
        };

        launchCandidate(async () => {
          const startedAt = performance.now();
          const hs = options.pskB64
            ? WasmHandshake.newPairing(options.deviceKey, options.hostPublicKeyB64, options.pskB64)
            : WasmHandshake.newChannel(options.deviceKey, options.hostPublicKeyB64);

          let initPacket: Uint8Array;
          try {
            initPacket = hs.buildInitPacket(JSON.stringify(clientHello));
          } catch (err) {
            hs.free();
            throw new TransportDialError("transport", String(err));
          }

          const piggybackB64 =
            initPacket.byteLength <= 4096 ? bytesToBase64Url(initPacket) : undefined;

          let dialed;
          try {
            dialed = await dialRelayTransport(
              options.hostId,
              hint,
              transportConstants.relayDialTimeoutMs,
              raceController.signal,
              piggybackB64,
            );
          } catch (err) {
            hs.free();
            throw err;
          }

          if (settled) {
            dialed.transport.close(1000, "race lost");
            hs.free();
            throw new TransportDialError("transport", "race lost");
          }

          return finishNoiseHandshake(
            dialed.transport,
            hs,
            initPacket,
            dialed.handshakeForwarded,
            startedAt,
          );
        }, relayUrl);

        if (nextRelayIdx < relayCandidates.length) {
          staggerTimer = setTimeout(() => {
            staggerTimer = undefined;
            launchNextRelay();
          }, transportConstants.relayStaggerDelayMs);
        }
      };

      if (lanFactories.length === 0) {
        launchNextRelay();
        return;
      }

      for (const factory of lanFactories) {
        launchCandidate(async () => {
          const transport = await factory();

          if (settled) {
            transport.close(1000, "race lost");
            throw new TransportDialError("transport", "race lost");
          }

          return runNoiseHandshake(
            transport,
            options.deviceKey,
            options.hostPublicKeyB64,
            options.pskB64,
            clientHello,
          );
        });
      }

      if (relayEligible && options.relay) {
        const primaryCandidateHint: RemoteRelayHint = {
          url: relayCandidates[0],
          accessKey: options.relay.accessKey,
        };

        prefetchTimer = setTimeout(() => {
          if (!settled && nextRelayIdx === 0) {
            void fetchRelayTicket(primaryCandidateHint, raceController.signal).catch(
              () => undefined,
            );
          }
        }, transportConstants.relayTicketPrefetchMs);

        relayTimer = setTimeout(() => {
          if (nextRelayIdx === 0) {
            launchNextRelay();
          }
        }, transportConstants.lanHeadStartMs);
      }
    });
  });
}

export async function dialForPairing(
  parsed: PairingUriDto,
  deviceKey: WasmDeviceKey,
  deviceName: string,
  appVersion: string,
): Promise<HandshakeOutcome> {
  const now = Math.max(1, Date.now());

  return raceDialAndHandshake({
    hostId: parsed.hostId,
    hostPublicKeyB64: parsed.hostPublicKeyB64,
    pskB64: parsed.pskB64,
    lanAddresses: parsed.lanAddresses,
    lanWtCertHashes: parsed.lanWtCertHashes,
    lanWssUrls: parsed.lanWssUrls,
    relay: parsed.relay ?? undefined,
    preference: "auto",
    deviceKey,
    deviceName,
    appVersion,
    allocateHelloMs: async () => now,
  });
}
