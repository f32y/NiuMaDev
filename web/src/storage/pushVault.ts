import { bytesToStandardBase64, standardBase64ToBytes } from "./pushCrypto";

/**
 * Lightweight, WASM-free IndexedDB + WebCrypto helper shared between the main thread
 * and the Service Worker (`sw.ts`) for per-host 32-byte E2EE Web Push keys.
 */

const DB_NAME = "nmd_remote_v3";
const DB_VERSION = 1;
const STORE_META = "meta";
const STORE_VAULT = "vault";
const STORE_SNAPSHOTS = "snapshots";
const STORE_BLOBS = "blobs";

const KEK_KEY = "kek-v3";
const PUSH_KEYS_KEY = "push-keys-v3";
const PUSH_KEYS_AAD = new TextEncoder().encode("nmd:web:push-keys:v3");

interface SealedBlob {
  v: 1;
  iv?: Uint8Array;
  ciphertext?: Uint8Array;
  plain?: Uint8Array;
}

function openVaultDb(): Promise<IDBDatabase> {
  return new Promise((resolve, reject) => {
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
}

async function rawGet<T>(store: string, key: string): Promise<T | undefined> {
  const db = await openVaultDb();

  return new Promise((resolve, reject) => {
    const tx = db.transaction(store, "readonly");
    const req = tx.objectStore(store).get(key);

    req.onsuccess = () => resolve(req.result as T | undefined);
    req.onerror = () => reject(req.error);
  });
}

async function rawPut<T>(store: string, key: string, value: T): Promise<void> {
  const db = await openVaultDb();

  return new Promise((resolve, reject) => {
    const tx = db.transaction(store, "readwrite");
    tx.objectStore(store).put(value, key);
    tx.oncomplete = () => resolve();
    tx.onerror = () => reject(tx.error);
  });
}

async function getOrCreateKek(): Promise<CryptoKey | null> {
  if (!globalThis.crypto?.subtle) return null;

  const existing = await rawGet<CryptoKey>(STORE_META, KEK_KEY);

  if (existing) return existing;

  const key = await crypto.subtle.generateKey({ name: "AES-GCM", length: 256 }, false, [
    "encrypt",
    "decrypt",
  ]);

  await rawPut(STORE_META, KEK_KEY, key);

  return key;
}

async function readPushKeyMap(): Promise<Record<string, string>> {
  const blob = await rawGet<SealedBlob>(STORE_VAULT, PUSH_KEYS_KEY);

  if (!blob) return {};

  try {
    let plain: Uint8Array;

    if (blob.plain) {
      plain = blob.plain;
    } else if (blob.iv && blob.ciphertext) {
      const kek = await getOrCreateKek();

      if (!kek) return {};

      const decrypted = await crypto.subtle.decrypt(
        {
          name: "AES-GCM",
          iv: blob.iv as BufferSource,
          additionalData: PUSH_KEYS_AAD as BufferSource,
        },
        kek,
        blob.ciphertext as BufferSource,
      );

      plain = new Uint8Array(decrypted);
    } else {
      return {};
    }

    const parsed = JSON.parse(new TextDecoder().decode(plain)) as Record<string, string>;

    return parsed && typeof parsed === "object" ? parsed : {};
  } catch {
    return {};
  }
}

async function writePushKeyMap(map: Record<string, string>): Promise<void> {
  const plaintext = new TextEncoder().encode(JSON.stringify(map));
  const kek = await getOrCreateKek();

  if (!kek) {
    await rawPut<SealedBlob>(STORE_VAULT, PUSH_KEYS_KEY, { v: 1, plain: plaintext });
    return;
  }

  const iv = crypto.getRandomValues(new Uint8Array(12));
  const encrypted = await crypto.subtle.encrypt(
    { name: "AES-GCM", iv, additionalData: PUSH_KEYS_AAD as BufferSource },
    kek,
    plaintext as BufferSource,
  );

  await rawPut<SealedBlob>(STORE_VAULT, PUSH_KEYS_KEY, {
    v: 1,
    iv,
    ciphertext: new Uint8Array(encrypted),
  });
}

/**
 * Loads or generates a persistent 32-byte E2EE push key (base64) for a paired host.
 */
export async function getOrCreateHostPushKeyB64(hostId: string): Promise<string> {
  const map = await readPushKeyMap();

  if (typeof map[hostId] === "string" && map[hostId].length >= 43) {
    return map[hostId];
  }

  const raw = crypto.getRandomValues(new Uint8Array(32));
  const b64 = bytesToStandardBase64(raw);
  map[hostId] = b64;
  await writePushKeyMap(map);

  return b64;
}

/**
 * Loads raw 32-byte E2EE push key for a host inside the Service Worker `push` event handler.
 */
export async function loadHostPushKeyBytes(hostId: string): Promise<Uint8Array | null> {
  const map = await readPushKeyMap();
  const b64 = map[hostId];

  if (!b64) return null;

  try {
    const bytes = standardBase64ToBytes(b64);

    return bytes.length === 32 ? bytes : null;
  } catch {
    return null;
  }
}

export async function deleteHostPushKey(hostId: string): Promise<void> {
  const map = await readPushKeyMap();

  if (!(hostId in map)) return;

  delete map[hostId];
  await writePushKeyMap(map);
}
