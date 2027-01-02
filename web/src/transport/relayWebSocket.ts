import {
  type RemoteRelayHint,
  WS_CLOSE_HOST_OFFLINE,
  WS_CLOSE_RELAY_QUOTA,
} from "../protocol/generated";
import { WebSocketByteTransport } from "./lanWebSocket";
import {
  type ByteTransport,
  TransportDialError,
  classifyWsClose,
  getTransportConstants,
  logDiagnostic,
} from "./types";
import {
  clearCachedRelayTicket,
  getCachedRelayTicket,
  putCachedRelayTicket,
} from "./vaultSync";

export function normalizeRelayOrigins(rawUrl: string): { httpOrigin: string; wsOrigin: string } {
  const parsed = new URL(rawUrl.trim());
  const cleanPath = parsed.pathname.replace(/\/+$/, "");

  const httpProto = parsed.protocol === "http:" || parsed.protocol === "ws:" ? "http:" : "https:";
  const wsProto = httpProto === "http:" ? "ws:" : "wss:";

  return {
    httpOrigin: `${httpProto}//${parsed.host}${cleanPath}`,
    wsOrigin: `${wsProto}//${parsed.host}${cleanPath}`,
  };
}

function ticketCacheKey(httpOrigin: string, accessKey: string): string {
  return `${httpOrigin}|${accessKey.slice(0, 8)}:${accessKey.length}`;
}

/**
 * Fetches or reuses a 30-second user-scoped HMAC ticket from `POST /v4/ticket`.
 * Safe to prefetch at t=150ms during Happy Eyeballs without waking any Durable Object.
 */
export async function fetchRelayTicket(
  relay: RemoteRelayHint,
  signal?: AbortSignal,
): Promise<string> {
  const { httpOrigin } = normalizeRelayOrigins(relay.url);
  const key = ticketCacheKey(httpOrigin, relay.accessKey);
  const cached = getCachedRelayTicket(key);

  if (cached) {
    return cached;
  }

  const resp = await fetch(`${httpOrigin}/v4/ticket`, {
    method: "POST",
    headers: {
      Authorization: `Bearer ${relay.accessKey}`,
    },
    cache: "no-store",
    signal,
  });

  if (resp.status === 401) {
    throw new TransportDialError("config", "Relay access key rejected (401)");
  }

  if (resp.status === 429) {
    throw new TransportDialError("relay_quota_exceeded", "Relay rate limited (429)");
  }

  if (!resp.ok) {
    throw new TransportDialError("transport", `Relay ticket HTTP ${resp.status}`);
  }

  const data = (await resp.json()) as { ticket?: string; expiresAtMs?: number };

  if (!data.ticket || typeof data.expiresAtMs !== "number") {
    throw new TransportDialError("transport", "Malformed relay ticket response");
  }

  putCachedRelayTicket(key, data.ticket, data.expiresAtMs);

  return data.ticket;
}

export interface RelayDialOutcome {
  transport: ByteTransport;
  handshakeForwarded: boolean;
}

/**
 * Tier 4 Relay transport: acquires a 30s ticket via CORS `POST /v4/ticket`, opens
 * `wss://<relay>/v4/client/<hostId>` with `Sec-WebSocket-Protocol: nmd.v4, nmd-ticket.<ticket>`
 * (plus optional `nmd-hs.<b64url>` piggybacked Noise msg1), and waits for `{"t":"open"}`.
 */
export async function dialRelayTransport(
  hostId: string,
  relay: RemoteRelayHint,
  timeoutMs: number,
  signal?: AbortSignal,
  piggybackInitB64Url?: string,
): Promise<RelayDialOutcome> {
  const { httpOrigin, wsOrigin } = normalizeRelayOrigins(relay.url);
  const cacheKey = ticketCacheKey(httpOrigin, relay.accessKey);

  let ticket = await fetchRelayTicket(relay, signal);

  try {
    return await connectRelayWithTicket(
      hostId,
      wsOrigin,
      ticket,
      timeoutMs,
      signal,
      piggybackInitB64Url,
    );
  } catch (err) {
    // If a cached ticket just expired or rotated, refresh once transparently.
    if (err instanceof TransportDialError && err.code === "transport") {
      clearCachedRelayTicket(cacheKey);

      if (!signal?.aborted) {
        ticket = await fetchRelayTicket(relay, signal);

        return connectRelayWithTicket(
          hostId,
          wsOrigin,
          ticket,
          timeoutMs,
          signal,
          piggybackInitB64Url,
        );
      }
    }

    throw err;
  }
}

async function connectRelayWithTicket(
  hostId: string,
  wsOrigin: string,
  ticket: string,
  timeoutMs: number,
  signal?: AbortSignal,
  piggybackInitB64Url?: string,
): Promise<RelayDialOutcome> {
  const endpoint = `${wsOrigin}/v4/client/${hostId}`;

  if (signal?.aborted) {
    throw new TransportDialError("transport", "relay dial aborted");
  }

  const protocols = ["nmd.v4", `nmd-ticket.${ticket}`];
  if (piggybackInitB64Url) {
    protocols.push(`nmd-hs.${piggybackInitB64Url}`);
  }

  const ws = new WebSocket(endpoint, protocols);
  ws.binaryType = "arraybuffer";

  const handshakeForwarded = await new Promise<boolean>((resolve, reject) => {
    let settled = false;
    let opened = false;

    const finish = (err?: Error, forwarded = false) => {
      if (settled) return;
      settled = true;
      clearTimeout(connectTimer);
      clearTimeout(openTimer);
      signal?.removeEventListener("abort", onAbort);
      ws.onopen = null;
      ws.onmessage = null;
      ws.onerror = null;
      ws.onclose = null;

      if (err) {
        try {
          ws.close(1000, "relay dial failed");
        } catch {
          // Ignore close error.
        }

        reject(err);
      } else {
        resolve(forwarded);
      }
    };

    const onAbort = () => finish(new TransportDialError("transport", "relay dial aborted"));

    const connectTimer = setTimeout(() => {
      if (!opened) {
        finish(new TransportDialError("timeout", "Relay WebSocket connect timed out"));
      }
    }, timeoutMs);

    const { relayOpenTimeoutMs } = getTransportConstants();
    const openTimer = setTimeout(() => {
      finish(new TransportDialError("host_offline", "Desktop host did not accept relay socket"));
    }, timeoutMs + relayOpenTimeoutMs);

    signal?.addEventListener("abort", onAbort, { once: true });

    ws.onopen = () => {
      opened = true;
    };

    ws.onmessage = (event: MessageEvent) => {
      if (typeof event.data === "string") {
        try {
          const parsed = JSON.parse(event.data) as { t?: string; hs?: boolean };

          if (parsed.t === "open") {
            finish(undefined, parsed.hs === true);
          }
        } catch {
          // Ignore malformed relay control frame.
        }
      }
    };

    ws.onerror = () => {
      finish(new TransportDialError("transport", `Relay socket error (${endpoint})`));
    };

    ws.onclose = (ev: CloseEvent) => {
      const classified = classifyWsClose(ev.code, ev.reason, false);
      const message =
        ev.code === WS_CLOSE_HOST_OFFLINE
          ? "Host offline on relay"
          : ev.code === WS_CLOSE_RELAY_QUOTA
            ? "Relay quota exceeded"
            : `Relay closed (${ev.code}${ev.reason ? `: ${ev.reason}` : ""})`;
      finish(new TransportDialError(classified.dialErrorKind, message));
    };
  });

  logDiagnostic(
    "info",
    "relay",
    `Relay channel opened for host ${hostId}${handshakeForwarded ? " (piggybacked)" : ""}`,
  );

  return {
    transport: new WebSocketByteTransport(ws, "relay", "relay", endpoint),
    handshakeForwarded,
  };
}
