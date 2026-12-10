/**
 * Zero-dependency WebCrypto Web Push gateway implementing:
 * - RFC 8292 VAPID ES256 JWT authentication
 * - RFC 8291 / RFC 8188 `aes128gcm` content encryption
 *
 * The relay never sees plaintext notification content: it receives ChaCha20-Poly1305
 * sealed payloads from the desktop host, wraps `{"h": host, "s": sealed}` in RFC 8291
 * encryption required by Apple/FCM/Mozilla push services, and forwards to the browser's
 * PushSubscription endpoint.
 */

export interface WebPushEnv {
  VAPID_PUBLIC_KEY?: string;
  VAPID_PRIVATE_KEY?: string;
  VAPID_SUBJECT?: string;
  WEBPUSH_EXTRA_HOSTS?: string;
}

interface WebPushSubscription {
  endpoint: string;
  p256dh: string;
  auth: string;
}

interface WebPushRelayRequest {
  token: string;
  environment?: string;
  host: string;
  sealed: string;
  collapse?: string;
}

const MAX_BODY_BYTES = 10_240;
const MAX_SEALED_B64_LEN = 3072;
const MAX_PUSHES_PER_MINUTE = 60;
const RECORD_SIZE = 4096;
const VAPID_EXPIRY_SECS = 12 * 60 * 60;
const HOST_ID_RE = /^[0-9a-hjkmnp-tv-z]{16}$/;
const TOPIC_RE = /^[A-Za-z0-9_-]{1,32}$/;

const ALLOWED_PUSH_HOST_SUFFIXES = [
  ".push.apple.com",
  "fcm.googleapis.com",
  ".push.services.mozilla.com",
  ".notify.windows.com",
  ".push.samsungosp.com",
  ".push.heytapmobile.com",
];

const endpointRateWindows = new Map<string, number[]>();

export function getVapidPublicKey(env: WebPushEnv): string | null {
  const pub = env.VAPID_PUBLIC_KEY?.trim();

  if (!pub) return null;

  try {
    const raw = base64UrlDecode(pub);

    if (raw.length !== 65 || raw[0] !== 0x04) {
      return null;
    }

    return pub;
  } catch {
    return null;
  }
}

export async function handleWebPushSend(
  request: Request,
  env: WebPushEnv,
  corsHeaders?: Headers,
): Promise<Response> {
  const withCors = (extra?: Record<string, string>): Headers => {
    const out = new Headers(corsHeaders);
    if (extra) {
      for (const [k, v] of Object.entries(extra)) out.set(k, v);
    }
    return out;
  };

  if (request.method !== "POST") {
    return new Response("method not allowed", { status: 405, headers: withCors() });
  }

  const vapidPub = getVapidPublicKey(env);
  const vapidPriv = env.VAPID_PRIVATE_KEY?.trim();
  const vapidSubject = env.VAPID_SUBJECT?.trim() || "https://nmd.f32.io";

  if (!vapidPub || !vapidPriv) {
    return Response.json({ error: "webpush_not_configured" }, { status: 501, headers: withCors() });
  }

  const rawText = await request.text();

  if (rawText.length > MAX_BODY_BYTES) {
    return Response.json({ error: "payload_too_large" }, { status: 413, headers: withCors() });
  }

  let body: WebPushRelayRequest;

  try {
    body = JSON.parse(rawText) as WebPushRelayRequest;
  } catch {
    return Response.json({ error: "invalid_json" }, { status: 400, headers: withCors() });
  }

  if (
    typeof body.token !== "string" ||
    typeof body.host !== "string" ||
    !HOST_ID_RE.test(body.host) ||
    typeof body.sealed !== "string" ||
    body.sealed.length === 0 ||
    body.sealed.length > MAX_SEALED_B64_LEN
  ) {
    return Response.json({ error: "invalid_fields" }, { status: 400, headers: withCors() });
  }

  const subscription = parseSubscription(body.token);

  if (!subscription) {
    return Response.json({ error: "invalid_subscription" }, { status: 400, headers: withCors() });
  }

  let endpointUrl: URL;

  try {
    endpointUrl = new URL(subscription.endpoint);
  } catch {
    return Response.json({ error: "invalid_endpoint_url" }, { status: 400, headers: withCors() });
  }

  if (!isAllowedPushEndpoint(endpointUrl, env.WEBPUSH_EXTRA_HOSTS)) {
    return Response.json(
      { error: "disallowed_push_endpoint" },
      { status: 403, headers: withCors() },
    );
  }

  if (!consumeEndpointRateLimit(subscription.endpoint)) {
    return Response.json({ error: "rate_limited" }, { status: 429, headers: withCors() });
  }

  let encryptedBody: Uint8Array;
  let authHeader: string;

  try {
    const innerPayload = new TextEncoder().encode(
      JSON.stringify({ h: body.host, s: body.sealed }),
    );

    encryptedBody = await encryptWebPushAes128Gcm(
      innerPayload,
      subscription.p256dh,
      subscription.auth,
    );

    const jwt = await signVapidJwt(
      endpointUrl.origin,
      vapidSubject,
      vapidPub,
      vapidPriv,
    );

    authHeader = `vapid t=${jwt}, k=${vapidPub}`;
  } catch (err) {
    return Response.json(
      { error: "webpush_crypto_error", detail: String(err) },
      { status: 500, headers: withCors() },
    );
  }

  const headers: Record<string, string> = {
    Authorization: authHeader,
    "Content-Type": "application/octet-stream",
    "Content-Encoding": "aes128gcm",
    TTL: "86400",
    Urgency: "high",
  };

  if (typeof body.collapse === "string" && TOPIC_RE.test(body.collapse)) {
    headers.Topic = body.collapse;
  }

  const upstream = await fetch(subscription.endpoint, {
    method: "POST",
    headers,
    body: encryptedBody,
  });

  if (upstream.status >= 200 && upstream.status < 300) {
    console.log(
      JSON.stringify({
        event: "webpush_sent",
        host: body.host,
        endpointHost: endpointUrl.host,
        upstreamStatus: upstream.status,
      }),
    );

    return Response.json(
      { ok: true, upstreamStatus: upstream.status, endpointHost: endpointUrl.host },
      { status: 200, headers: withCors({ "cache-control": "no-store" }) },
    );
  }

  const errText = await upstream.text().catch(() => "");

  console.warn(
    JSON.stringify({
      event: "webpush_failed",
      host: body.host,
      endpointHost: endpointUrl.host,
      upstreamStatus: upstream.status,
      detail: errText.slice(0, 300),
    }),
  );

  return Response.json(
    {
      error: "upstream_rejected",
      upstreamStatus: upstream.status,
      endpointHost: endpointUrl.host,
      detail: errText.slice(0, 300),
    },
    { status: upstream.status, headers: withCors({ "cache-control": "no-store" }) },
  );
}

function parseSubscription(rawToken: string): WebPushSubscription | null {
  try {
    const parsed = JSON.parse(rawToken) as Partial<WebPushSubscription> & {
      keys?: { p256dh?: string; auth?: string };
    };

    const endpoint = typeof parsed.endpoint === "string" ? parsed.endpoint.trim() : "";
    const p256dh =
      typeof parsed.p256dh === "string"
        ? parsed.p256dh.trim()
        : typeof parsed.keys?.p256dh === "string"
          ? parsed.keys.p256dh.trim()
          : "";
    const auth =
      typeof parsed.auth === "string"
        ? parsed.auth.trim()
        : typeof parsed.keys?.auth === "string"
          ? parsed.keys.auth.trim()
          : "";

    if (!endpoint || !p256dh || !auth) return null;

    const pubBytes = base64UrlDecode(p256dh);
    const authBytes = base64UrlDecode(auth);

    if (pubBytes.length !== 65 || pubBytes[0] !== 0x04 || authBytes.length !== 16) {
      return null;
    }

    return { endpoint, p256dh, auth };
  } catch {
    return null;
  }
}

export function isAllowedPushEndpoint(
  url: URL,
  extraHostsRaw: string | undefined,
): boolean {
  if (url.protocol !== "https:") return false;
  if (url.username || url.password) return false;

  const host = url.hostname.toLowerCase();

  if (
    host === "localhost" ||
    host.endsWith(".local") ||
    /^\d+\.\d+\.\d+\.\d+$/.test(host) ||
    host.includes(":")
  ) {
    return false;
  }

  for (const suffix of ALLOWED_PUSH_HOST_SUFFIXES) {
    if (suffix.startsWith(".")) {
      if (host.endsWith(suffix) && host.length > suffix.length) return true;
    } else if (host === suffix) {
      return true;
    }
  }

  if (extraHostsRaw) {
    const extras = extraHostsRaw
      .split(",")
      .map((entry) => entry.trim().toLowerCase())
      .filter((entry) => entry.length > 0);

    for (const entry of extras) {
      if (entry.startsWith(".")) {
        if (host.endsWith(entry) && host.length > entry.length) return true;
      } else if (host === entry) {
        return true;
      }
    }
  }

  return false;
}

function consumeEndpointRateLimit(endpoint: string): boolean {
  const now = Date.now();
  const cutoff = now - 60_000;
  const history = (endpointRateWindows.get(endpoint) ?? []).filter((ts) => ts > cutoff);

  if (history.length >= MAX_PUSHES_PER_MINUTE) {
    endpointRateWindows.set(endpoint, history);

    return false;
  }

  history.push(now);
  endpointRateWindows.set(endpoint, history);

  if (endpointRateWindows.size > 4096) {
    const oldest = endpointRateWindows.keys().next().value;

    if (oldest !== undefined) {
      endpointRateWindows.delete(oldest);
    }
  }

  return true;
}

/**
 * Encrypts a UTF-8 Web Push payload per RFC 8291 (aes128gcm) and RFC 8188.
 */
export async function encryptWebPushAes128Gcm(
  plaintext: Uint8Array,
  uaPublicB64Url: string,
  authSecretB64Url: string,
): Promise<Uint8Array> {
  const uaPublicBytes = base64UrlDecode(uaPublicB64Url);
  const authSecret = base64UrlDecode(authSecretB64Url);

  if (uaPublicBytes.length !== 65 || uaPublicBytes[0] !== 0x04) {
    throw new Error("Invalid p256dh public key");
  }

  if (authSecret.length !== 16) {
    throw new Error("Invalid auth secret");
  }

  const uaPublicKey = await crypto.subtle.importKey(
    "raw",
    uaPublicBytes,
    { name: "ECDH", namedCurve: "P-256" },
    false,
    [],
  );

  const asKeyPair = (await crypto.subtle.generateKey(
    { name: "ECDH", namedCurve: "P-256" },
    true,
    ["deriveBits"],
  )) as CryptoKeyPair;

  const asPublicBytes = new Uint8Array(
    await crypto.subtle.exportKey("raw", asKeyPair.publicKey),
  );

  const ecdhSecret = new Uint8Array(
    await crypto.subtle.deriveBits(
      { name: "ECDH", public: uaPublicKey },
      asKeyPair.privateKey,
      256,
    ),
  );

  // RFC 8291 Section 3.3: IKM = HKDF(salt=auth_secret, ikm=ecdh_secret, info="WebPush: info\0" || ua_pub || as_pub, 32)
  const keyInfoPrefix = new TextEncoder().encode("WebPush: info\0");
  const keyInfo = concatBytes(keyInfoPrefix, uaPublicBytes, asPublicBytes);
  const prkKey = await hmacSha256(authSecret, ecdhSecret);
  const ikm = await hkdfExpandSingle(prkKey, keyInfo, 32);

  // RFC 8291 Section 3.4 & RFC 8188 Section 2.2/2.3
  const salt = crypto.getRandomValues(new Uint8Array(16));
  const prk = await hmacSha256(salt, ikm);
  const cek = await hkdfExpandSingle(
    prk,
    new TextEncoder().encode("Content-Encoding: aes128gcm\0"),
    16,
  );
  const nonce = await hkdfExpandSingle(
    prk,
    new TextEncoder().encode("Content-Encoding: nonce\0"),
    12,
  );

  const aesKey = await crypto.subtle.importKey("raw", cek, { name: "AES-GCM" }, false, [
    "encrypt",
  ]);

  // Final record delimiter 0x02 (RFC 8188 Section 2)
  const padded = concatBytes(plaintext, new Uint8Array([0x02]));
  const ciphertext = new Uint8Array(
    await crypto.subtle.encrypt({ name: "AES-GCM", iv: nonce, tagLength: 128 }, aesKey, padded),
  );

  // RFC 8188 Section 2.1 header: salt(16) || rs(4 BE) || idlen(1) || keyid(65)
  const header = new Uint8Array(16 + 4 + 1 + asPublicBytes.length);
  header.set(salt, 0);
  const view = new DataView(header.buffer);
  view.setUint32(16, RECORD_SIZE, false);
  header[20] = asPublicBytes.length;
  header.set(asPublicBytes, 21);

  return concatBytes(header, ciphertext);
}

/**
 * Signs an RFC 8292 VAPID ES256 JWT using raw base64url P-256 public + private keys.
 */
export async function signVapidJwt(
  audienceOrigin: string,
  subject: string,
  publicKeyB64Url: string,
  privateKeyB64Url: string,
): Promise<string> {
  const pubRaw = base64UrlDecode(publicKeyB64Url);

  if (pubRaw.length !== 65 || pubRaw[0] !== 0x04) {
    throw new Error("Invalid VAPID public key");
  }

  const jwk: JsonWebKey = {
    kty: "EC",
    crv: "P-256",
    x: base64UrlEncode(pubRaw.slice(1, 33)),
    y: base64UrlEncode(pubRaw.slice(33, 65)),
    d: privateKeyB64Url.trim(),
    ext: false,
  };

  const signingKey = await crypto.subtle.importKey(
    "jwk",
    jwk,
    { name: "ECDSA", namedCurve: "P-256" },
    false,
    ["sign"],
  );

  const headerB64 = base64UrlEncode(
    new TextEncoder().encode(JSON.stringify({ typ: "JWT", alg: "ES256" })),
  );
  const exp = Math.floor(Date.now() / 1000) + VAPID_EXPIRY_SECS;
  const claimsB64 = base64UrlEncode(
    new TextEncoder().encode(JSON.stringify({ aud: audienceOrigin, exp, sub: subject })),
  );
  const signingInput = `${headerB64}.${claimsB64}`;

  const signature = new Uint8Array(
    await crypto.subtle.sign(
      { name: "ECDSA", hash: "SHA-256" },
      signingKey,
      new TextEncoder().encode(signingInput),
    ),
  );

  return `${signingInput}.${base64UrlEncode(signature)}`;
}

async function hmacSha256(keyBytes: Uint8Array, data: Uint8Array): Promise<Uint8Array> {
  const key = await crypto.subtle.importKey(
    "raw",
    keyBytes,
    { name: "HMAC", hash: "SHA-256" },
    false,
    ["sign"],
  );
  const sig = await crypto.subtle.sign("HMAC", key, data);

  return new Uint8Array(sig);
}

async function hkdfExpandSingle(
  prk: Uint8Array,
  info: Uint8Array,
  length: number,
): Promise<Uint8Array> {
  const digest = await hmacSha256(prk, concatBytes(info, new Uint8Array([0x01])));

  return digest.slice(0, length);
}

function concatBytes(...parts: Uint8Array[]): Uint8Array {
  const total = parts.reduce((sum, p) => sum + p.length, 0);
  const out = new Uint8Array(total);
  let offset = 0;

  for (const part of parts) {
    out.set(part, offset);
    offset += part.length;
  }

  return out;
}

export function base64UrlEncode(bytes: Uint8Array): string {
  let binary = "";

  for (let i = 0; i < bytes.length; i++) {
    binary += String.fromCharCode(bytes[i]);
  }

  return btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/g, "");
}

export function base64UrlDecode(encoded: string): Uint8Array {
  const padded = encoded.replace(/-/g, "+").replace(/_/g, "/") + "===".slice((encoded.length + 3) % 4);
  const binary = atob(padded);
  const out = new Uint8Array(binary.length);

  for (let i = 0; i < binary.length; i++) {
    out[i] = binary.charCodeAt(i);
  }

  return out;
}
