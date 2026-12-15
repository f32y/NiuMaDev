import { type RemoteRelayHint, getRelayUrls } from "../protocol/types";
import { normalizeRelayOrigins } from "./relayWebSocket";
import { logDiagnostic } from "./types";

export function isWebPushSupported(): boolean {
  return (
    typeof window !== "undefined" &&
    "serviceWorker" in navigator &&
    "PushManager" in window &&
    "Notification" in window
  );
}

export function base64UrlToUint8Array(encoded: string): Uint8Array<ArrayBuffer> {
  const padded =
    encoded.replace(/-/g, "+").replace(/_/g, "/") + "===".slice((encoded.length + 3) % 4);
  const binary = atob(padded);
  const buf = new ArrayBuffer(binary.length);
  const bytes = new Uint8Array(buf);

  for (let i = 0; i < binary.length; i++) {
    bytes[i] = binary.charCodeAt(i);
  }

  return bytes;
}

function bytesToBase64Url(bytes: Uint8Array): string {
  let binary = "";

  for (let i = 0; i < bytes.length; i++) {
    binary += String.fromCharCode(bytes[i]);
  }

  return btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/g, "");
}

function arrayBuffersEqual(a: ArrayBuffer | null, b: Uint8Array): boolean {
  if (!a || a.byteLength !== b.byteLength) return false;

  const viewA = new Uint8Array(a);

  for (let i = 0; i < b.byteLength; i++) {
    if (viewA[i] !== b[i]) return false;
  }

  return true;
}

export function buildWebPushRelayEndpoint(relayUrl: string): string {
  const { httpOrigin } = normalizeRelayOrigins(relayUrl);

  return `${httpOrigin}/v3/webpush`;
}

export async function fetchRelayVapidPublicKey(relayUrl: string): Promise<string> {
  const { httpOrigin } = normalizeRelayOrigins(relayUrl);
  const resp = await fetch(`${httpOrigin}/v3/webpush/vapid-key`, {
    method: "GET",
    cache: "no-cache",
  });

  if (resp.status === 501) {
    throw new Error("Relay server does not have VAPID Web Push keys configured yet.");
  }

  if (!resp.ok) {
    throw new Error(`Failed to fetch VAPID key (HTTP ${resp.status})`);
  }

  const data = (await resp.json()) as { publicKey?: string };

  if (!data.publicKey) {
    throw new Error("Malformed VAPID key response from relay");
  }

  return data.publicKey;
}

export function serializePushSubscription(sub: PushSubscription): string {
  const json = sub.toJSON();
  const p256dh =
    json.keys?.p256dh ??
    (sub.getKey("p256dh") ? bytesToBase64Url(new Uint8Array(sub.getKey("p256dh")!)) : "");
  const auth =
    json.keys?.auth ??
    (sub.getKey("auth") ? bytesToBase64Url(new Uint8Array(sub.getKey("auth")!)) : "");

  if (!sub.endpoint || !p256dh || !auth) {
    throw new Error("Browser PushSubscription is missing encryption keys");
  }

  return JSON.stringify({
    endpoint: sub.endpoint,
    p256dh,
    auth,
  });
}

export async function getExistingPushSubscription(): Promise<PushSubscription | null> {
  if (!isWebPushSupported()) return null;

  try {
    const reg = await navigator.serviceWorker.ready;

    return await reg.pushManager.getSubscription();
  } catch {
    return null;
  }
}

export interface ResolvedWebPushRelay {
  relayUrl: string;
  vapidPublicKey: string;
}

/**
 * Resolves the first relay URL in a host's relay list that supports Web Push (skipping 501
 * pure-WS relay nodes such as self-hosted VPS relays).
 */
export async function resolveWebPushRelay(
  relay: RemoteRelayHint,
): Promise<ResolvedWebPushRelay> {
  const candidates = getRelayUrls(relay);
  let lastError: Error | null = null;

  for (const relayUrl of candidates) {
    const { httpOrigin } = normalizeRelayOrigins(relayUrl);

    try {
      const resp = await fetch(`${httpOrigin}/v3/webpush/vapid-key`, {
        method: "GET",
        cache: "no-cache",
      });

      if (resp.status === 501) {
        logDiagnostic("info", "webpush", `Skipping relay without Web Push (501): ${relayUrl}`);
        continue;
      }

      if (!resp.ok) {
        lastError = new Error(`Failed to fetch VAPID key from ${relayUrl} (HTTP ${resp.status})`);
        continue;
      }

      const data = (await resp.json()) as { publicKey?: string };

      if (!data.publicKey) {
        lastError = new Error(`Malformed VAPID key response from ${relayUrl}`);
        continue;
      }

      return { relayUrl, vapidPublicKey: data.publicKey };
    } catch (err) {
      lastError = err instanceof Error ? err : new Error(String(err));
    }
  }

  throw (
    lastError ??
    new Error("None of the configured relay servers have VAPID Web Push keys configured.")
  );
}

export async function ensureBrowserPushSubscriptionFromKey(
  vapidKeyB64Url: string,
): Promise<PushSubscription> {
  if (!isWebPushSupported()) {
    throw new Error("Web Push is not supported in this browser context.");
  }

  const applicationServerKey = base64UrlToUint8Array(vapidKeyB64Url);
  const reg = await navigator.serviceWorker.ready;
  const existing = await reg.pushManager.getSubscription();

  if (existing && arrayBuffersEqual(existing.options.applicationServerKey, applicationServerKey)) {
    return existing;
  }

  if (existing) {
    logDiagnostic("info", "webpush", "VAPID key changed; rotating browser PushSubscription");
    await existing.unsubscribe().catch(() => false);
  }

  const sub = await reg.pushManager.subscribe({
    userVisibleOnly: true,
    applicationServerKey,
  });

  logDiagnostic("info", "webpush", `Subscribed browser Web Push (${new URL(sub.endpoint).host})`);

  return sub;
}

export async function ensureBrowserPushSubscription(relayUrl: string): Promise<PushSubscription> {
  if (!isWebPushSupported()) {
    throw new Error("Web Push is not supported in this browser context.");
  }

  const vapidKeyB64Url = await fetchRelayVapidPublicKey(relayUrl);

  return ensureBrowserPushSubscriptionFromKey(vapidKeyB64Url);
}

export async function ensureBrowserPushSubscriptionForRelay(
  relay: RemoteRelayHint,
): Promise<{ subscription: PushSubscription; relayUrl: string }> {
  const { relayUrl, vapidPublicKey } = await resolveWebPushRelay(relay);
  const subscription = await ensureBrowserPushSubscriptionFromKey(vapidPublicKey);

  return { subscription, relayUrl };
}

export async function unsubscribeBrowserPush(): Promise<void> {
  const existing = await getExistingPushSubscription();

  if (existing) {
    await existing.unsubscribe().catch(() => false);
    logDiagnostic("info", "webpush", "Unsubscribed browser Web Push");
  }
}
