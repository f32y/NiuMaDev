const CHANNEL_NAME = "nmd-vault-sync-v3";

type SyncMessage =
  | { type: "hosts_changed" }
  | { type: "relay_ticket"; cacheKey: string; ticket: string; expiresAtMs: number };

interface CachedTicket {
  ticket: string;
  expiresAtMs: number;
}

const ticketCache = new Map<string, CachedTicket>();
const hostListeners = new Set<() => void>();
let channel: BroadcastChannel | null = null;

function ensureChannel(): BroadcastChannel | null {
  if (typeof BroadcastChannel === "undefined") return null;

  if (!channel) {
    channel = new BroadcastChannel(CHANNEL_NAME);
    channel.onmessage = (event: MessageEvent<SyncMessage>) => {
      const msg = event.data;

      if (!msg || typeof msg !== "object") return;

      if (msg.type === "hosts_changed") {
        for (const listener of hostListeners) {
          listener();
        }
      } else if (msg.type === "relay_ticket") {
        ticketCache.set(msg.cacheKey, {
          ticket: msg.ticket,
          expiresAtMs: msg.expiresAtMs,
        });
      }
    };
  }

  return channel;
}

export function subscribeVaultSync(listener: () => void): () => void {
  ensureChannel();
  hostListeners.add(listener);

  return () => hostListeners.delete(listener);
}

export function notifyHostsChanged(): void {
  ensureChannel()?.postMessage({ type: "hosts_changed" } satisfies SyncMessage);
}

export function getCachedRelayTicket(cacheKey: string): string | null {
  ensureChannel();
  const entry = ticketCache.get(cacheKey);

  // Leave a 4-second safety margin before ticket expiry.
  if (entry && entry.expiresAtMs > Date.now() + 4_000) {
    return entry.ticket;
  }

  ticketCache.delete(cacheKey);

  return null;
}

export function putCachedRelayTicket(
  cacheKey: string,
  ticket: string,
  expiresAtMs: number,
): void {
  ticketCache.set(cacheKey, { ticket, expiresAtMs });
  ensureChannel()?.postMessage({
    type: "relay_ticket",
    cacheKey,
    ticket,
    expiresAtMs,
  } satisfies SyncMessage);
}

export function clearCachedRelayTicket(cacheKey: string): void {
  ticketCache.delete(cacheKey);
}
