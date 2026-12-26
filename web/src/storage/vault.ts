import type { PairedHostEndpoints, RemoteHostHello } from "../protocol/generated";
import type { PairedHostRecord } from "../protocol/types";
import {
  WasmDeviceKey,
  allocateMonotonicHelloMs,
  ensureWasmReady,
  mergeHostHelloEndpointsJson,
} from "../wasm/loader";

const DB_NAME = "nmd_remote_v3";
const DB_VERSION = 1;
const STORE_META = "meta";
const STORE_VAULT = "vault";
const STORE_SNAPSHOTS = "snapshots";
const STORE_BLOBS = "blobs";

const KEK_KEY = "kek-v3";
const IDENTITY_KEY = "identity-v3";
const HOSTS_KEY = "hosts-v3";

const IDENTITY_AAD = new TextEncoder().encode("nmd:web:identity:v3");
const HOSTS_AAD = new TextEncoder().encode("nmd:web:hosts:v3");

let dbPromise: Promise<IDBDatabase> | null = null;

export function openRemoteDb(): Promise<IDBDatabase> {
  if (dbPromise) return dbPromise;

  dbPromise = new Promise((resolve, reject) => {
    const req = indexedDB.open(DB_NAME, DB_VERSION);

    req.onupgradeneeded = () => {
      const db = req.result;

      if (!db.objectStoreNames.contains(STORE_META)) db.createObjectStore(STORE_META);
      if (!db.objectStoreNames.contains(STORE_VAULT)) db.createObjectStore(STORE_VAULT);
      if (!db.objectStoreNames.contains(STORE_SNAPSHOTS)) db.createObjectStore(STORE_SNAPSHOTS);
      if (!db.objectStoreNames.contains(STORE_BLOBS)) db.createObjectStore(STORE_BLOBS);
    };

    req.onsuccess = () => resolve(req.result);
    req.onerror = () => reject(req.error ?? new Error("Failed to open IndexedDB"));
  });

  return dbPromise;
}

export async function idbGet<T>(store: string, key: string): Promise<T | undefined> {
  const db = await openRemoteDb();

  return new Promise((resolve, reject) => {
    const tx = db.transaction(store, "readonly");
    const req = tx.objectStore(store).get(key);

    req.onsuccess = () => resolve(req.result as T | undefined);
    req.onerror = () => reject(req.error);
  });
}

export async function idbPut<T>(store: string, key: string, value: T): Promise<void> {
  const db = await openRemoteDb();

  return new Promise((resolve, reject) => {
    const tx = db.transaction(store, "readwrite");
    tx.objectStore(store).put(value, key);
    tx.oncomplete = () => resolve();
    tx.onerror = () => reject(tx.error);
  });
}

export async function idbDelete(store: string, key: string): Promise<void> {
  const db = await openRemoteDb();

  return new Promise((resolve, reject) => {
    const tx = db.transaction(store, "readwrite");
    tx.objectStore(store).delete(key);
    tx.oncomplete = () => resolve();
    tx.onerror = () => reject(tx.error);
  });
}

export async function idbAllEntries<T>(store: string): Promise<Array<{ key: string; value: T }>> {
  const db = await openRemoteDb();

  return new Promise((resolve, reject) => {
    const tx = db.transaction(store, "readonly");
    const obj = tx.objectStore(store);
    const out: Array<{ key: string; value: T }> = [];
    const cursorReq = obj.openCursor();

    cursorReq.onsuccess = () => {
      const cursor = cursorReq.result;

      if (!cursor) {
        resolve(out);
        return;
      }

      out.push({ key: String(cursor.key), value: cursor.value as T });
      cursor.continue();
    };

    cursorReq.onerror = () => reject(cursorReq.error);
  });
}

async function getOrCreateKek(): Promise<CryptoKey | null> {
  if (!globalThis.crypto?.subtle) {
    // Non-secure HTTP fallback (local dev only); HTTPS Cloudflare Pages always has crypto.subtle.
    return null;
  }

  const existing = await idbGet<CryptoKey>(STORE_META, KEK_KEY);

  if (existing) return existing;

  const key = await crypto.subtle.generateKey({ name: "AES-GCM", length: 256 }, false, [
    "encrypt",
    "decrypt",
  ]);

  await idbPut(STORE_META, KEK_KEY, key);

  return key;
}

interface SealedBlob {
  v: 1;
  iv?: Uint8Array;
  ciphertext?: Uint8Array;
  plain?: Uint8Array;
}

async function sealBytes(plaintext: Uint8Array, aad: Uint8Array): Promise<SealedBlob> {
  const kek = await getOrCreateKek();

  if (!kek) {
    return { v: 1, plain: plaintext };
  }

  const iv = crypto.getRandomValues(new Uint8Array(12));
  const encrypted = await crypto.subtle.encrypt(
    { name: "AES-GCM", iv, additionalData: aad as BufferSource },
    kek,
    plaintext as BufferSource,
  );

  return { v: 1, iv, ciphertext: new Uint8Array(encrypted) };
}

async function unsealBytes(blob: SealedBlob, aad: Uint8Array): Promise<Uint8Array> {
  if (blob.plain) return blob.plain;

  if (!blob.iv || !blob.ciphertext) {
    throw new Error("Corrupt sealed vault entry");
  }

  const kek = await getOrCreateKek();

  if (!kek) {
    throw new Error("WebCrypto unavailable to decrypt sealed vault entry");
  }

  const plain = await crypto.subtle.decrypt(
    { name: "AES-GCM", iv: blob.iv as BufferSource, additionalData: aad as BufferSource },
    kek,
    blob.ciphertext as BufferSource,
  );

  return new Uint8Array(plain);
}

/**
 * Browser vault storing the X25519 DeviceKey and paired hosts in IndexedDB sealed with a
 * non-extractable WebCrypto AES-GCM-256 KEK. Supports an in-memory ephemeral Guest mode.
 */
export class WebVault {
  private guestMode = false;
  private ephemeralKey: WasmDeviceKey | null = null;
  private ephemeralHosts: PairedHostRecord[] = [];

  setGuestMode(enabled: boolean): void {
    this.guestMode = enabled;
    this.ephemeralKey = null;
    this.ephemeralHosts = [];
  }

  isGuestMode(): boolean {
    return this.guestMode;
  }

  async requestPersistentStorage(): Promise<boolean> {
    if (this.guestMode || !navigator.storage?.persist) return false;

    try {
      return await navigator.storage.persist();
    } catch {
      return false;
    }
  }

  async loadOrCreateDeviceKey(): Promise<WasmDeviceKey> {
    await ensureWasmReady();

    if (this.guestMode) {
      if (!this.ephemeralKey) {
        this.ephemeralKey = WasmDeviceKey.generate();
      }

      return WasmDeviceKey.fromCombinedBytes(this.ephemeralKey.toCombinedBytes());
    }

    const stored = await idbGet<SealedBlob>(STORE_VAULT, IDENTITY_KEY);

    if (stored) {
      try {
        const plain = await unsealBytes(stored, IDENTITY_AAD);

        return WasmDeviceKey.fromCombinedBytes(plain);
      } catch {
        // Fall through to regenerate if KEK or vault entry was reset.
      }
    }

    const fresh = WasmDeviceKey.generate();
    const sealed = await sealBytes(fresh.toCombinedBytes(), IDENTITY_AAD);

    await idbPut(STORE_VAULT, IDENTITY_KEY, sealed);

    return fresh;
  }

  async listHosts(): Promise<PairedHostRecord[]> {
    if (this.guestMode) {
      return structuredClone(this.ephemeralHosts);
    }

    const stored = await idbGet<SealedBlob>(STORE_VAULT, HOSTS_KEY);

    if (!stored) return [];

    try {
      const plain = await unsealBytes(stored, HOSTS_AAD);
      const parsed = JSON.parse(new TextDecoder().decode(plain)) as PairedHostRecord[];

      return Array.isArray(parsed) ? parsed : [];
    } catch {
      return [];
    }
  }

  async getHost(hostId: string): Promise<PairedHostRecord | undefined> {
    const list = await this.listHosts();

    return list.find((h) => h.hostId === hostId);
  }

  private async saveHosts(hosts: PairedHostRecord[]): Promise<void> {
    if (this.guestMode) {
      this.ephemeralHosts = structuredClone(hosts);
      return;
    }

    const bytes = new TextEncoder().encode(JSON.stringify(hosts));
    const sealed = await sealBytes(bytes, HOSTS_AAD);

    await idbPut(STORE_VAULT, HOSTS_KEY, sealed);
  }

  async upsertHost(record: PairedHostRecord): Promise<PairedHostRecord[]> {
    const hosts = await this.listHosts();
    const idx = hosts.findIndex((h) => h.hostId === record.hostId);

    if (idx >= 0) {
      hosts[idx] = record;
    } else {
      hosts.push(record);
    }

    await this.saveHosts(hosts);

    return hosts;
  }

  async removeHost(hostId: string): Promise<PairedHostRecord[]> {
    const hosts = (await this.listHosts()).filter((h) => h.hostId !== hostId);

    await this.saveHosts(hosts);

    return hosts;
  }

  async updateHost(
    hostId: string,
    updater: (record: PairedHostRecord) => PairedHostRecord,
  ): Promise<PairedHostRecord | undefined> {
    const hosts = await this.listHosts();
    const idx = hosts.findIndex((h) => h.hostId === hostId);

    if (idx < 0) return undefined;

    const updated = updater(hosts[idx]);
    hosts[idx] = updated;

    await this.saveHosts(hosts);

    return updated;
  }

  /**
   * Allocates a strictly monotonic `hello_ms` per host so concurrent tabs or minor clock skew
   * never fail desktop anti-replay checks (`client_hello.hello_ms <= paired.last_hello_ms`).
   */
  async allocateHelloMs(hostId: string, nowMs = Date.now()): Promise<number> {
    await ensureWasmReady();
    const hosts = await this.listHosts();
    const idx = hosts.findIndex((h) => h.hostId === hostId);

    if (idx < 0) {
      return allocateMonotonicHelloMs(0, nowMs);
    }

    const next = allocateMonotonicHelloMs(hosts[idx].lastSentHelloMs, nowMs);
    hosts[idx] = { ...hosts[idx], lastSentHelloMs: next };

    await this.saveHosts(hosts);

    return next;
  }

  async applyHostHello(
    hostId: string,
    hello: RemoteHostHello,
    connectedAtMs = Date.now(),
  ): Promise<PairedHostRecord | undefined> {
    await ensureWasmReady();

    return this.updateHost(hostId, (existing) => {
      const currentEndpoints: PairedHostEndpoints = {
        lanAddresses: existing.lanAddresses,
        lanWtCertHashes: existing.lanWtCertHashes,
        lanWssUrls: existing.lanWssUrls,
        relay: existing.relay,
      };

      const merged = JSON.parse(
        mergeHostHelloEndpointsJson(JSON.stringify(currentEndpoints), JSON.stringify(hello)),
      ) as PairedHostEndpoints;

      return {
        ...existing,
        hostName: hello.hostName,
        platform: hello.platform,
        appVersion: hello.appVersion,
        lastConnectedAtMs: connectedAtMs,
        lanAddresses: merged.lanAddresses ?? [],
        lanWtCertHashes: merged.lanWtCertHashes ?? [],
        lanWssUrls: merged.lanWssUrls ?? [],
        relay: merged.relay,
      };
    });
  }
}

export const webVault = new WebVault();

export function buildHostRecordFromPairing(
  hostPublicKeyB64: string,
  hello: RemoteHostHello,
  fallbackWtHashes: string[],
  fallbackWssUrls: string[],
  nowMs: number,
  helloMs: number,
): PairedHostRecord {
  const fallbackEndpoints: PairedHostEndpoints = {
    lanAddresses: [],
    lanWtCertHashes: fallbackWtHashes,
    lanWssUrls: fallbackWssUrls,
  };
  const merged = JSON.parse(
    mergeHostHelloEndpointsJson(JSON.stringify(fallbackEndpoints), JSON.stringify(hello)),
  ) as PairedHostEndpoints;

  return {
    hostId: hello.hostId,
    hostPublicKeyB64,
    hostName: hello.hostName,
    platform: hello.platform,
    appVersion: hello.appVersion,
    lanAddresses: merged.lanAddresses ?? [],
    lanWtCertHashes: merged.lanWtCertHashes ?? [],
    lanWssUrls: merged.lanWssUrls ?? [],
    manualLanAddresses: [],
    relay: merged.relay,
    pairedAtMs: nowMs,
    lastConnectedAtMs: nowMs,
    lastSentHelloMs: helloMs,
  };
}

export function detectBrowserDeviceName(): string {
  const ua = navigator.userAgent;

  const browser = ua.includes("Edg/")
    ? "Edge"
    : ua.includes("Chrome/") && !ua.includes("Edg/")
      ? "Chrome"
      : ua.includes("Firefox/")
        ? "Firefox"
        : ua.includes("Safari/")
          ? "Safari"
          : "Browser";

  const os = /iPhone|iPad|iPod/.test(ua)
    ? "iOS"
    : ua.includes("Android")
      ? "Android"
      : ua.includes("Mac OS X")
        ? "macOS"
        : ua.includes("Windows")
          ? "Windows"
          : ua.includes("Linux")
            ? "Linux"
            : "Web";

  return `${browser} on ${os}`;
}

export { STORE_BLOBS, STORE_SNAPSHOTS };
