import type { RemoteFeedEntry, RemoteHostInfo } from "../protocol/types";
import { STORE_BLOBS, STORE_SNAPSHOTS, idbAllEntries, idbDelete, idbGet, idbPut } from "./vault";

const MAX_BLOB_CACHE_BYTES = 50 * 1024 * 1024;

interface CachedHostEntry {
  info: RemoteHostInfo;
  feed: RemoteFeedEntry[];
  savedAtMs: number;
}

interface CachedChatEntry {
  snapshotJson: string;
  revision: number;
  savedAtMs: number;
}

interface CachedBlobEntry {
  mediaType: string;
  bytes: Uint8Array;
  byteLength: number;
  accessedAtMs: number;
}

export async function loadCachedHostData(hostId: string): Promise<CachedHostEntry | undefined> {
  try {
    return await idbGet<CachedHostEntry>(STORE_SNAPSHOTS, `host:${hostId}`);
  } catch {
    return undefined;
  }
}

export async function saveCachedHostData(
  hostId: string,
  info: RemoteHostInfo,
  feed: RemoteFeedEntry[],
): Promise<void> {
  try {
    await idbPut<CachedHostEntry>(STORE_SNAPSHOTS, `host:${hostId}`, {
      info,
      feed,
      savedAtMs: Date.now(),
    });
  } catch {
    // Ignore quota errors for opportunistic cold-start cache.
  }
}

export async function loadCachedChatSnapshot(
  hostId: string,
  chatId: string,
): Promise<CachedChatEntry | undefined> {
  try {
    return await idbGet<CachedChatEntry>(STORE_SNAPSHOTS, `chat:${hostId}:${chatId}`);
  } catch {
    return undefined;
  }
}

export async function saveCachedChatSnapshot(
  hostId: string,
  chatId: string,
  snapshotJson: string,
  revision: number,
): Promise<void> {
  try {
    await idbPut<CachedChatEntry>(STORE_SNAPSHOTS, `chat:${hostId}:${chatId}`, {
      snapshotJson,
      revision,
      savedAtMs: Date.now(),
    });
  } catch {
    // Ignore quota errors for opportunistic cold-start cache.
  }
}

export async function getCachedBlob(
  blobId: string,
): Promise<{ mediaType: string; bytes: Uint8Array } | undefined> {
  try {
    const entry = await idbGet<CachedBlobEntry>(STORE_BLOBS, blobId);

    if (!entry) return undefined;

    void idbPut<CachedBlobEntry>(STORE_BLOBS, blobId, {
      ...entry,
      accessedAtMs: Date.now(),
    });

    return { mediaType: entry.mediaType, bytes: entry.bytes };
  } catch {
    return undefined;
  }
}

export async function putCachedBlob(
  blobId: string,
  mediaType: string,
  bytes: Uint8Array,
): Promise<void> {
  if (bytes.byteLength > 16 * 1024 * 1024) return;

  try {
    await idbPut<CachedBlobEntry>(STORE_BLOBS, blobId, {
      mediaType,
      bytes,
      byteLength: bytes.byteLength,
      accessedAtMs: Date.now(),
    });

    await evictBlobLruIfNeeded();
  } catch {
    // Ignore cache persistence errors.
  }
}

async function evictBlobLruIfNeeded(): Promise<void> {
  const all = await idbAllEntries<CachedBlobEntry>(STORE_BLOBS);
  let total = all.reduce((sum, entry) => sum + entry.value.byteLength, 0);

  if (total <= MAX_BLOB_CACHE_BYTES) return;

  all.sort((a, b) => a.value.accessedAtMs - b.value.accessedAtMs);

  for (const item of all) {
    if (total <= MAX_BLOB_CACHE_BYTES * 0.8) break;

    await idbDelete(STORE_BLOBS, item.key);
    total -= item.value.byteLength;
  }
}
