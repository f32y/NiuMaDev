import { chacha20poly1305 } from "@noble/ciphers/chacha.js";

export type RemotePushType =
  | "turn_finished"
  | "turn_failed"
  | "approval_needed"
  | "question_asked"
  | "artifact_review_needed";

export const ALL_REMOTE_PUSH_KINDS: RemotePushType[] = [
  "turn_finished",
  "turn_failed",
  "approval_needed",
  "question_asked",
  "artifact_review_needed",
];

export interface RemotePushPayload {
  v: number;
  host: string;
  chatId: string;
  pushType: RemotePushType;
  title: string;
  body: string;
  at: number;
}

const NONCE_LEN = 12;
const TAG_LEN = 16;
const MAX_SEALED_PUSH_B64_LEN = 3072;
const REMOTE_PUSH_PAYLOAD_VERSION = 3;

export function bytesToStandardBase64(bytes: Uint8Array): string {
  let binary = "";

  for (let i = 0; i < bytes.length; i++) {
    binary += String.fromCharCode(bytes[i]);
  }

  return btoa(binary);
}

export function standardBase64ToBytes(encoded: string): Uint8Array {
  const binary = atob(encoded.trim());
  const out = new Uint8Array(binary.length);

  for (let i = 0; i < binary.length; i++) {
    out[i] = binary.charCodeAt(i);
  }

  return out;
}

/**
 * Decrypts a v3 ChaCha20-Poly1305 sealed push payload using `expectedHostId` as AAD.
 * Mirrors `nmd_remote_core::open_push_payload` without requiring WASM startup in the Service Worker.
 */
export function openSealedPushPayload(
  keyBytes: Uint8Array,
  expectedHostId: string,
  sealedB64: string,
): RemotePushPayload {
  if (keyBytes.length !== 32) {
    throw new Error("Push key must be 32 bytes");
  }

  if (sealedB64.length > MAX_SEALED_PUSH_B64_LEN) {
    throw new Error("Sealed push payload exceeds size limit");
  }

  const combined = standardBase64ToBytes(sealedB64);

  if (combined.length < NONCE_LEN + TAG_LEN) {
    throw new Error("Sealed push shorter than nonce + tag");
  }

  const nonce = combined.slice(0, NONCE_LEN);
  const ciphertext = combined.slice(NONCE_LEN);
  const aad = new TextEncoder().encode(expectedHostId);

  const plaintext = chacha20poly1305(keyBytes, nonce, aad).decrypt(ciphertext);
  const payload = JSON.parse(new TextDecoder().decode(plaintext)) as RemotePushPayload;

  if (payload.v !== REMOTE_PUSH_PAYLOAD_VERSION) {
    throw new Error("Unsupported push payload version");
  }

  if (payload.host !== expectedHostId) {
    throw new Error("Push payload host mismatch");
  }

  return payload;
}

/**
 * Encrypts a `RemotePushPayload` with ChaCha20-Poly1305 (used in tests for cross-verification).
 */
export function sealPushPayloadForTest(
  keyBytes: Uint8Array,
  payload: RemotePushPayload,
  nonce: Uint8Array,
): string {
  const json = new TextEncoder().encode(JSON.stringify(payload));
  const aad = new TextEncoder().encode(payload.host);
  const ciphertext = chacha20poly1305(keyBytes, nonce, aad).encrypt(json);
  const combined = new Uint8Array(nonce.length + ciphertext.length);
  combined.set(nonce, 0);
  combined.set(ciphertext, nonce.length);

  return bytesToStandardBase64(combined);
}
