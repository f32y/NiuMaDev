import { type PushEnv, PushGateway } from "./push";
import { type WebPushEnv, getVapidPublicKey, handleWebPushSend } from "./webpush";

export { PushGateway };

export interface Env extends PushEnv, WebPushEnv {
  HOST_ROOM: DurableObjectNamespace;
  OWNER_DIRECTORY: DurableObjectNamespace;
  PUSH_GATEWAY: DurableObjectNamespace;
  ACCESS_KEYS?: string;
  TICKET_SECRET?: string;
  CORS_ORIGINS?: string;
  PUSH_HOST?: string;
}

const HOST_ID_RE = /^[0-9a-hjkmnp-tv-z]{16}$/;
const CONN_ID_RE = /^[0-9a-f]{16}$/;
const MAX_RELAY_FRAME_BYTES = 128 * 1024;
const ACCEPT_TIMEOUT_MS = 15_000;
const TICKET_TTL_MS = 30_000;
const FAILED_AUTH_LIMIT_PER_MIN = 20;
const AUTH_BURST_LIMIT_PER_MIN = 120;
const CLOSE_HOST_OFFLINE = 4404;
const DEFAULT_CORS_ORIGINS = ["https://nmd.f32.io"];
const WS_SUBPROTOCOL_V4 = "nmd.v4";
const WS_TICKET_PREFIX = "nmd-ticket.";
const WS_HANDSHAKE_PREFIX = "nmd-hs.";
const MAX_PIGGYBACK_BYTES = 4096;
const MAX_STANDBY_PER_HOST = 2;

const failedAuthAttempts = new Map<string, number[]>();
const authBurstAttempts = new Map<string, number[]>();

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    const url = new URL(request.url);
    const path = url.pathname;
    const cors = buildCorsHeaders(request, env.CORS_ORIGINS);

    if (
      request.method === "OPTIONS" &&
      (path === "/health" ||
        path === "/v4/ticket" ||
        path === "/v4/hosts" ||
        path === "/v4/webpush/vapid-key" ||
        path === "/v4/webpush")
    ) {
      return new Response(null, { status: 204, headers: cors });
    }

    if (path === "/health") {
      return Response.json(
        {
          ok: true,
          version: 4,
          capabilities: { standby: true, piggyback: true },
        },
        { headers: cors },
      );
    }

    if (path === "/v4/webpush/vapid-key") {
      if (request.method !== "GET") {
        return new Response("method not allowed", { status: 405, headers: cors });
      }

      const publicKey = getVapidPublicKey(env);

      if (!publicKey) {
        return Response.json({ error: "webpush_not_configured" }, { status: 501, headers: cors });
      }

      const headers = new Headers(cors);
      headers.set("cache-control", "public, max-age=300");

      return Response.json({ publicKey }, { status: 200, headers });
    }

    if (path === "/v4/push") {
      if (env.PUSH_HOST && url.hostname !== env.PUSH_HOST) {
        return new Response("forbidden host", { status: 403 });
      }

      const stub = env.PUSH_GATEWAY.get(env.PUSH_GATEWAY.idFromName("apns"));

      return stub.fetch(request);
    }

    const clientIp = request.headers.get("cf-connecting-ip") ?? "unknown";

    if (isRateLimited(failedAuthAttempts, clientIp, FAILED_AUTH_LIMIT_PER_MIN)) {
      return new Response("too many requests", { status: 429, headers: cors });
    }

    if (path === "/v4/ticket") {
      if (request.method !== "POST") {
        return new Response("method not allowed", { status: 405, headers: cors });
      }

      const user = await authenticateBearerUser(request, env.ACCESS_KEYS);

      if (!user) {
        recordAttempt(failedAuthAttempts, clientIp);

        return new Response("unauthorized", { status: 401, headers: cors });
      }

      if (!allowAttempt(authBurstAttempts, clientIp, AUTH_BURST_LIMIT_PER_MIN)) {
        return new Response("too many requests", { status: 429, headers: cors });
      }

      const issued = await mintRelayTicket(user, env);

      if (!issued) {
        return new Response("relay not configured", { status: 503, headers: cors });
      }

      const headers = new Headers(cors);

      headers.set("cache-control", "no-store");

      return Response.json(issued, { status: 200, headers });
    }

    if (path === "/v4/hosts") {
      if (request.method !== "GET") {
        return new Response("method not allowed", { status: 405, headers: cors });
      }

      const user = await authenticateBearerUser(request, env.ACCESS_KEYS);

      if (!user) {
        recordAttempt(failedAuthAttempts, clientIp);

        return new Response("unauthorized", { status: 401, headers: cors });
      }

      if (!allowAttempt(authBurstAttempts, clientIp, AUTH_BURST_LIMIT_PER_MIN)) {
        return new Response("too many requests", { status: 429, headers: cors });
      }

      const stub = env.OWNER_DIRECTORY.get(env.OWNER_DIRECTORY.idFromName(user));
      const dirResp = await stub.fetch("https://owner-directory.internal/list");
      const body = await dirResp.text();
      const headers = new Headers(cors);
      headers.set("content-type", "application/json; charset=utf-8");
      headers.set("cache-control", "no-store");

      return new Response(body, { status: dirResp.status, headers });
    }

    const clientMatch = path.match(/^\/v4\/client\/([0-9a-hjkmnp-tv-z]{16})$/);

    if (clientMatch) {
      const origin = request.headers.get("origin");

      if (origin && !isAllowedOrigin(origin, env.CORS_ORIGINS)) {
        return new Response("forbidden origin", { status: 403 });
      }

      const hostId = clientMatch[1];
      const authResult = await authenticateClientSocket(request, env);

      if (!authResult) {
        recordAttempt(failedAuthAttempts, clientIp);

        return new Response("unauthorized", { status: 401 });
      }

      if (!allowAttempt(authBurstAttempts, clientIp, AUTH_BURST_LIMIT_PER_MIN)) {
        return new Response("too many requests", { status: 429 });
      }

      return forwardToHostRoom(
        request,
        env,
        hostId,
        "client",
        authResult.user,
        undefined,
        authResult.subprotocol,
        authResult.piggybackB64,
      );
    }

    const user = await authenticateBearerUser(request, env.ACCESS_KEYS);

    if (!user) {
      recordAttempt(failedAuthAttempts, clientIp);

      return new Response("unauthorized", { status: 401, headers: cors });
    }

    if (!allowAttempt(authBurstAttempts, clientIp, AUTH_BURST_LIMIT_PER_MIN)) {
      return new Response("too many requests", { status: 429, headers: cors });
    }

    if (path === "/v4/webpush") {
      return handleWebPushSend(request, env, cors);
    }

    const hostControlMatch = path.match(/^\/v4\/host\/([0-9a-hjkmnp-tv-z]{16})$/);

    if (hostControlMatch) {
      const hostId = hostControlMatch[1];

      return forwardToHostRoom(request, env, hostId, "host-control", user, undefined, undefined, undefined);
    }

    const hostStandbyMatch = path.match(/^\/v4\/host\/([0-9a-hjkmnp-tv-z]{16})\/standby$/);

    if (hostStandbyMatch) {
      const hostId = hostStandbyMatch[1];

      return forwardToHostRoom(request, env, hostId, "host-standby", user, undefined, undefined, undefined);
    }

    const hostAcceptMatch = path.match(/^\/v4\/host\/([0-9a-hjkmnp-tv-z]{16})\/accept\/([0-9a-f]{16})$/);

    if (hostAcceptMatch) {
      const hostId = hostAcceptMatch[1];
      const connId = hostAcceptMatch[2];

      return forwardToHostRoom(request, env, hostId, "host-accept", user, connId, undefined, undefined);
    }

    return new Response("not found", { status: 404 });
  },
};

function parseAllowedOrigins(rawOrigins: string | undefined): string[] {
  return rawOrigins
    ? rawOrigins
        .split(",")
        .map((entry) => entry.trim())
        .filter((entry) => entry.length > 0)
    : DEFAULT_CORS_ORIGINS;
}

function isAllowedOrigin(origin: string, rawOrigins: string | undefined): boolean {
  const allowed = parseAllowedOrigins(rawOrigins);

  return allowed.includes("*") || allowed.includes(origin);
}

function buildCorsHeaders(request: Request, rawOrigins: string | undefined): Headers {
  const headers = new Headers();
  const origin = request.headers.get("origin");

  if (!origin) {
    return headers;
  }

  const allowed = parseAllowedOrigins(rawOrigins);

  if (allowed.includes("*")) {
    headers.set("access-control-allow-origin", "*");
  } else if (allowed.includes(origin)) {
    headers.set("access-control-allow-origin", origin);
    headers.set("vary", "Origin");
  } else {
    return headers;
  }

  headers.set("access-control-allow-methods", "GET, POST, OPTIONS");
  headers.set("access-control-allow-headers", "Authorization, Content-Type");
  headers.set("access-control-max-age", "86400");

  return headers;
}

function forwardToHostRoom(
  request: Request,
  env: Env,
  hostId: string,
  role: string,
  user: string,
  connId: string | undefined,
  subprotocol: string | undefined,
  piggybackB64: string | undefined,
): Promise<Response> {
  const headers = new Headers(request.headers);

  headers.set("x-relay-role", role);
  headers.set("x-relay-user", user);
  headers.set("x-relay-host-id", hostId);

  if (connId) {
    headers.set("x-relay-conn-id", connId);
  }

  if (subprotocol) {
    headers.set("x-relay-subprotocol", subprotocol);
  }

  if (piggybackB64) {
    headers.set("x-relay-handshake", piggybackB64);
  }

  const stub = env.HOST_ROOM.get(env.HOST_ROOM.idFromName(hostId));

  return stub.fetch(new Request(request.url, { method: request.method, headers }));
}

function isRateLimited(store: Map<string, number[]>, ip: string, limit: number): boolean {
  const cutoff = Date.now() - 60_000;
  const list = (store.get(ip) ?? []).filter((ts) => ts > cutoff);

  if (list.length === 0) {
    store.delete(ip);

    return false;
  }

  store.set(ip, list);

  return list.length >= limit;
}

function recordAttempt(store: Map<string, number[]>, ip: string): void {
  const now = Date.now();
  const cutoff = now - 60_000;
  const list = (store.get(ip) ?? []).filter((ts) => ts > cutoff);

  list.push(now);
  store.set(ip, list);

  if (store.size > 4096) {
    const oldest = store.keys().next().value;

    if (oldest !== undefined) {
      store.delete(oldest);
    }
  }
}

function allowAttempt(store: Map<string, number[]>, ip: string, limit: number): boolean {
  if (isRateLimited(store, ip, limit)) {
    return false;
  }

  recordAttempt(store, ip);

  return true;
}

function parseAccessKeysTable(rawKeys: string | undefined): Record<string, string> | null {
  if (!rawKeys) {
    return null;
  }

  try {
    return JSON.parse(rawKeys) as Record<string, string>;
  } catch {
    return null;
  }
}

async function authenticateBearerUser(request: Request, rawKeys: string | undefined): Promise<string | null> {
  const table = parseAccessKeysTable(rawKeys);

  if (!table) {
    return null;
  }

  const auth = request.headers.get("authorization") ?? "";

  if (!auth.startsWith("Bearer ")) {
    return null;
  }

  const presented = auth.slice("Bearer ".length).trim();

  if (presented.length < 16) {
    return null;
  }

  const presentedHash = await sha256Hex(presented);
  let matchedUser: string | null = null;

  for (const [user, expectedHex] of Object.entries(table)) {
    if (typeof expectedHex === "string" && timingSafeEqualHex(presentedHash, expectedHex.toLowerCase())) {
      matchedUser = user;
    }
  }

  return matchedUser;
}

interface ClientSocketAuth {
  user: string;
  subprotocol?: string;
  piggybackB64?: string;
}

function validatePiggybackB64(raw: string | null | undefined): string | undefined {
  if (!raw) return undefined;
  const trimmed = raw.trim();
  if (!trimmed || trimmed.length > MAX_PIGGYBACK_BYTES * 2) return undefined;
  const decoded = decodeBase64Url(trimmed);
  if (!decoded || decoded.byteLength === 0 || decoded.byteLength > MAX_PIGGYBACK_BYTES) {
    return undefined;
  }
  return trimmed;
}

function extractPiggybackB64(request: Request, protocols: string[]): string | undefined {
  const fromHeader = validatePiggybackB64(request.headers.get("x-nmd-handshake"));
  if (fromHeader) return fromHeader;

  const hsProto = protocols.find((proto) => proto.startsWith(WS_HANDSHAKE_PREFIX));
  if (!hsProto) return undefined;

  return validatePiggybackB64(hsProto.slice(WS_HANDSHAKE_PREFIX.length));
}

async function authenticateClientSocket(request: Request, env: Env): Promise<ClientSocketAuth | null> {
  const protoHeader = request.headers.get("sec-websocket-protocol") ?? "";
  const protocols = protoHeader
    ? protoHeader
        .split(",")
        .map((part) => part.trim())
        .filter((part) => part.length > 0)
    : [];
  const piggybackB64 = extractPiggybackB64(request, protocols);

  const bearerUser = await authenticateBearerUser(request, env.ACCESS_KEYS);

  if (bearerUser) {
    return { user: bearerUser, piggybackB64 };
  }

  if (protocols.length === 0) {
    return null;
  }

  const ticketProto = protocols.find((proto) => proto.startsWith(WS_TICKET_PREFIX));

  if (!ticketProto || !protocols.includes(WS_SUBPROTOCOL_V4)) {
    return null;
  }

  const ticket = ticketProto.slice(WS_TICKET_PREFIX.length);
  const user = await verifyRelayTicket(ticket, env);

  if (!user) {
    return null;
  }

  return { user, subprotocol: WS_SUBPROTOCOL_V4, piggybackB64 };
}

interface TicketPayload {
  u: string;
  exp: number;
}

async function deriveTicketKey(env: Env): Promise<CryptoKey | null> {
  const material = env.TICKET_SECRET ?? env.ACCESS_KEYS;

  if (!material) {
    return null;
  }

  const raw = await crypto.subtle.digest(
    "SHA-256",
    new TextEncoder().encode(`nmd-relay-ticket-v4:${material}`),
  );

  return crypto.subtle.importKey("raw", raw, { name: "HMAC", hash: "SHA-256" }, false, [
    "sign",
    "verify",
  ]);
}

async function mintRelayTicket(
  user: string,
  env: Env,
): Promise<{ ticket: string; expiresAtMs: number } | null> {
  const key = await deriveTicketKey(env);

  if (!key) {
    return null;
  }

  const expiresAtMs = Date.now() + TICKET_TTL_MS;
  const payload: TicketPayload = { u: user, exp: expiresAtMs };
  const payloadB64 = encodeBase64Url(new TextEncoder().encode(JSON.stringify(payload)));
  const sigBuf = await crypto.subtle.sign("HMAC", key, new TextEncoder().encode(payloadB64));
  const sigB64 = encodeBase64Url(new Uint8Array(sigBuf));

  return {
    ticket: `${payloadB64}.${sigB64}`,
    expiresAtMs,
  };
}

async function verifyRelayTicket(ticket: string, env: Env): Promise<string | null> {
  const dot = ticket.indexOf(".");

  if (dot <= 0 || dot !== ticket.lastIndexOf(".")) {
    return null;
  }

  const payloadB64 = ticket.slice(0, dot);
  const sigB64 = ticket.slice(dot + 1);
  const sigBytes = decodeBase64Url(sigB64);
  const key = await deriveTicketKey(env);

  if (!sigBytes || !key) {
    return null;
  }

  const valid = await crypto.subtle.verify(
    "HMAC",
    key,
    sigBytes,
    new TextEncoder().encode(payloadB64),
  );

  if (!valid) {
    return null;
  }

  const payloadBytes = decodeBase64Url(payloadB64);

  if (!payloadBytes) {
    return null;
  }

  let parsed: TicketPayload;

  try {
    parsed = JSON.parse(new TextDecoder().decode(payloadBytes)) as TicketPayload;
  } catch {
    return null;
  }

  if (typeof parsed.u !== "string" || typeof parsed.exp !== "number" || parsed.exp <= Date.now()) {
    return null;
  }

  const table = parseAccessKeysTable(env.ACCESS_KEYS);

  if (!table || !Object.prototype.hasOwnProperty.call(table, parsed.u)) {
    return null;
  }

  return parsed.u;
}

function encodeBase64Url(bytes: Uint8Array): string {
  let binary = "";

  for (let i = 0; i < bytes.length; i++) {
    binary += String.fromCharCode(bytes[i]);
  }

  return btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/g, "");
}

function decodeBase64Url(raw: string): Uint8Array | null {
  if (!/^[A-Za-z0-9_-]+$/.test(raw)) {
    return null;
  }

  const padded = raw.replace(/-/g, "+").replace(/_/g, "/") + "=".repeat((4 - (raw.length % 4)) % 4);

  try {
    const binary = atob(padded);
    const out = new Uint8Array(binary.length);

    for (let i = 0; i < binary.length; i++) {
      out[i] = binary.charCodeAt(i);
    }

    return out;
  } catch {
    return null;
  }
}

async function sha256Hex(input: string): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(input));
  const bytes = new Uint8Array(digest);
  let out = "";

  for (let i = 0; i < bytes.length; i++) {
    out += bytes[i].toString(16).padStart(2, "0");
  }

  return out;
}

function timingSafeEqualHex(a: string, b: string): boolean {
  if (a.length !== b.length) {
    return false;
  }

  let diff = 0;

  for (let i = 0; i < a.length; i++) {
    diff |= a.charCodeAt(i) ^ b.charCodeAt(i);
  }

  return diff === 0;
}

function randomConnId(): string {
  const bytes = new Uint8Array(8);

  crypto.getRandomValues(bytes);

  let out = "";

  for (let i = 0; i < bytes.length; i++) {
    out += bytes[i].toString(16).padStart(2, "0");
  }

  return out;
}

interface HostBinding {
  owner: string;
  tokenHash: string;
}

interface HostPresenceMeta {
  hostId: string;
  owner: string;
}

interface OnlineHostEntry {
  hostId: string;
  name?: string;
  platform?: string;
  connectedAtMs: number;
}

interface PendingClientEntry {
  connId: string;
  expiresAtMs: number;
}

const VALID_HOST_PLATFORMS = new Set(["macos", "windows", "linux", "ios", "android", "web", "other"]);

function parseHostNameHeader(request: Request): string | undefined {
  const raw = (request.headers.get("x-host-name") ?? "").trim();

  if (!raw || raw.length > 256) {
    return undefined;
  }

  const bytes = decodeBase64Url(raw);

  if (!bytes || bytes.length === 0 || bytes.length > 192) {
    return undefined;
  }

  try {
    const decoded = new TextDecoder("utf-8", { fatal: true }).decode(bytes).trim();

    if (!decoded) {
      return undefined;
    }

    return [...decoded].slice(0, 64).join("");
  } catch {
    return undefined;
  }
}

function parseHostPlatformHeader(request: Request): string | undefined {
  const raw = (request.headers.get("x-host-platform") ?? "").trim().toLowerCase();

  return VALID_HOST_PLATFORMS.has(raw) ? raw : undefined;
}

export class OwnerDirectory {
  private readonly state: DurableObjectState;

  constructor(state: DurableObjectState) {
    this.state = state;
  }

  async fetch(request: Request): Promise<Response> {
    const url = new URL(request.url);

    if (request.method === "GET" && url.pathname === "/list") {
      const map = (await this.state.storage.get<Record<string, OnlineHostEntry>>("hosts")) ?? {};
      const hosts = Object.values(map).sort((a, b) => a.hostId.localeCompare(b.hostId));

      return Response.json({ hosts }, { status: 200 });
    }

    if (request.method === "POST" && url.pathname === "/online") {
      const entry = (await request.json()) as OnlineHostEntry;

      if (!entry || !HOST_ID_RE.test(entry.hostId)) {
        return new Response("bad request", { status: 400 });
      }

      const map = (await this.state.storage.get<Record<string, OnlineHostEntry>>("hosts")) ?? {};
      map[entry.hostId] = {
        hostId: entry.hostId,
        ...(entry.name ? { name: entry.name } : {}),
        ...(entry.platform ? { platform: entry.platform } : {}),
        connectedAtMs: entry.connectedAtMs || Date.now(),
      };
      await this.state.storage.put("hosts", map);

      return new Response(null, { status: 204 });
    }

    if (request.method === "POST" && url.pathname === "/offline") {
      const body = (await request.json()) as { hostId?: string };

      if (!body?.hostId || !HOST_ID_RE.test(body.hostId)) {
        return new Response("bad request", { status: 400 });
      }

      const map = (await this.state.storage.get<Record<string, OnlineHostEntry>>("hosts")) ?? {};

      if (Object.prototype.hasOwnProperty.call(map, body.hostId)) {
        delete map[body.hostId];
        await this.state.storage.put("hosts", map);
      }

      return new Response(null, { status: 204 });
    }

    return new Response("not found", { status: 404 });
  }
}

export class HostRoom {
  private readonly state: DurableObjectState;
  private readonly env: Env;

  constructor(state: DurableObjectState, env: Env) {
    this.state = state;
    this.env = env;

    // Zero-wake keepalive replies while hibernated.
    this.state.setWebSocketAutoResponse(
      new WebSocketRequestResponsePair('{"t":"ping"}', '{"t":"pong"}'),
    );
  }

  async fetch(request: Request): Promise<Response> {
    if (request.headers.get("upgrade")?.toLowerCase() !== "websocket") {
      return new Response("upgrade required", { status: 426 });
    }

    const role = request.headers.get("x-relay-role") ?? "";
    const user = request.headers.get("x-relay-user") ?? "";
    const hostId = request.headers.get("x-relay-host-id") ?? "";
    const connId = request.headers.get("x-relay-conn-id") ?? "";
    const subprotocol = request.headers.get("x-relay-subprotocol") ?? undefined;
    const piggybackB64 = request.headers.get("x-relay-handshake") ?? undefined;

    if (!HOST_ID_RE.test(hostId) || !user) {
      return new Response("bad request", { status: 400 });
    }

    if (role === "host-control") {
      return this.handleHostControl(request, user, hostId);
    }

    if (role === "host-standby") {
      return this.handleHostStandby(request, user);
    }

    if (role === "host-accept") {
      if (!CONN_ID_RE.test(connId)) {
        return new Response("invalid conn id", { status: 400 });
      }

      return this.handleHostAccept(request, user, connId);
    }

    if (role === "client") {
      return this.handleClient(user, hostId, subprotocol, piggybackB64);
    }

    return new Response("not found", { status: 404 });
  }

  private async handleHostControl(request: Request, user: string, hostId: string): Promise<Response> {
    const hostToken = (request.headers.get("x-host-token") ?? "").trim();

    if (hostToken.length < 32) {
      return new Response("missing host token", { status: 401 });
    }

    const tokenHash = await sha256Hex(hostToken);
    const existing = await this.state.storage.get<HostBinding>("binding");

    if (existing) {
      if (existing.owner !== user || !timingSafeEqualHex(existing.tokenHash, tokenHash)) {
        return new Response("forbidden", { status: 403 });
      }
    } else {
      await this.state.storage.put("binding", { owner: user, tokenHash } satisfies HostBinding);
    }

    await this.state.storage.put("presence", { hostId, owner: user } satisfies HostPresenceMeta);

    // Replace any stale control socket for this host.
    for (const sock of this.state.getWebSockets("control")) {
      try {
        sock.close(1000, "replaced");
      } catch {
        // Ignore already-closed sockets.
      }
    }

    const pair = new WebSocketPair();

    this.state.acceptWebSocket(pair[1], ["control"]);

    const hostName = parseHostNameHeader(request);
    const hostPlatform = parseHostPlatformHeader(request);
    await this.notifyOwnerOnline(user, {
      hostId,
      ...(hostName ? { name: hostName } : {}),
      ...(hostPlatform ? { platform: hostPlatform } : {}),
      connectedAtMs: Date.now(),
    });

    return new Response(null, { status: 101, webSocket: pair[0] });
  }

  private async handleHostStandby(request: Request, user: string): Promise<Response> {
    const hostToken = (request.headers.get("x-host-token") ?? "").trim();
    const binding = await this.state.storage.get<HostBinding>("binding");

    if (!binding || binding.owner !== user || !timingSafeEqualHex(binding.tokenHash, await sha256Hex(hostToken))) {
      return new Response("forbidden", { status: 403 });
    }

    if (this.state.getWebSockets("control").length === 0) {
      return new Response("host control offline", { status: 409 });
    }

    const idleStandby = this.getIdleStandbySockets();

    while (idleStandby.length >= MAX_STANDBY_PER_HOST) {
      const evicted = idleStandby.shift();
      try {
        evicted?.close(1000, "standby evicted");
      } catch {
        // Ignore already-closed sockets.
      }
    }

    const pair = new WebSocketPair();
    this.state.acceptWebSocket(pair[1], ["host-standby"]);
    pair[1].serializeAttachment({ role: "standby" });

    return new Response(null, { status: 101, webSocket: pair[0] });
  }

  private async handleHostAccept(request: Request, user: string, connId: string): Promise<Response> {
    const hostToken = (request.headers.get("x-host-token") ?? "").trim();
    const binding = await this.state.storage.get<HostBinding>("binding");

    if (!binding || binding.owner !== user || !timingSafeEqualHex(binding.tokenHash, await sha256Hex(hostToken))) {
      return new Response("forbidden", { status: 403 });
    }

    const clientSocks = this.state.getWebSockets(`c:${connId}`);

    if (clientSocks.length === 0) {
      return new Response("client departed", { status: 410 });
    }

    const pair = new WebSocketPair();

    this.state.acceptWebSocket(pair[1], ["host-data", `h:${connId}`]);
    pair[1].serializeAttachment({ role: "host-data", connId });

    await this.removePending(connId);

    for (const client of clientSocks) {
      const meta = client.deserializeAttachment() as { initB64?: string } | null;
      let forwarded = false;

      if (meta?.initB64) {
        const initBytes = decodeBase64Url(meta.initB64);
        client.serializeAttachment({ role: "client-data", connId });

        if (initBytes) {
          try {
            pair[1].send(initBytes);
            forwarded = true;
          } catch {
            // Ignore send race if host closed simultaneously.
          }
        }
      }

      try {
        client.send(
          JSON.stringify(forwarded ? { t: "open", id: connId, hs: true } : { t: "open", id: connId }),
        );
      } catch {
        // Ignore send race if client closed simultaneously.
      }
    }

    return new Response(null, { status: 101, webSocket: pair[0] });
  }

  private async handleClient(
    user: string,
    hostId: string,
    subprotocol: string | undefined,
    piggybackB64: string | undefined,
  ): Promise<Response> {
    const binding = await this.state.storage.get<HostBinding>("binding");
    const controls = this.state.getWebSockets("control");
    const pair = new WebSocketPair();
    const headers = subprotocol ? { "sec-websocket-protocol": subprotocol } : undefined;

    if (!binding || binding.owner !== user || controls.length === 0) {
      if (binding && binding.owner === user && controls.length === 0) {
        this.state.waitUntil(this.notifyOwnerOffline(user, hostId));
      }

      this.state.acceptWebSocket(pair[1], ["closing"]);
      pair[1].close(CLOSE_HOST_OFFLINE, "host offline");

      return new Response(null, { status: 101, webSocket: pair[0], headers });
    }

    const connId = randomConnId();

    this.state.acceptWebSocket(pair[1], ["client-data", `c:${connId}`]);

    // Fast path: claim a warm standby host socket with zero Relay -> Host RTT.
    const standbyPool = this.getIdleStandbySockets();
    const standby = standbyPool[0];

    if (standby) {
      standby.serializeAttachment({ role: "host-data", connId });
      pair[1].serializeAttachment({ role: "client-data", connId });

      let forwarded = false;
      if (piggybackB64) {
        const initBytes = decodeBase64Url(piggybackB64);
        if (initBytes) {
          try {
            standby.send(initBytes);
            forwarded = true;
          } catch {
            // Fall through to normal client send if standby send raced with close.
          }
        }
      }

      try {
        pair[1].send(
          JSON.stringify(forwarded ? { t: "open", id: connId, hs: true } : { t: "open", id: connId }),
        );
      } catch {
        // Ignore immediate close race.
      }

      if (standbyPool.length <= 1) {
        try {
          controls[0].send(JSON.stringify({ t: "replenish" }));
        } catch {
          // Best-effort replenish signal.
        }
      }

      return new Response(null, { status: 101, webSocket: pair[0], headers });
    }

    pair[1].serializeAttachment({
      role: "client-data",
      connId,
      ...(piggybackB64 ? { initB64: piggybackB64 } : {}),
    });

    // Wake desktop host first so its /accept socket opens in parallel with pending-timeout persistence.
    try {
      controls[0].send(JSON.stringify({ t: "conn", id: connId }));
    } catch {
      pair[1].close(CLOSE_HOST_OFFLINE, "host unavailable");

      return new Response(null, { status: 101, webSocket: pair[0], headers });
    }

    await this.recordPending(connId, Date.now() + ACCEPT_TIMEOUT_MS);

    return new Response(null, { status: 101, webSocket: pair[0], headers });
  }

  private getIdleStandbySockets(): WebSocket[] {
    return this.state.getWebSockets("host-standby").filter((sock) => {
      const meta = sock.deserializeAttachment() as { role?: string } | null;
      return meta?.role === "standby";
    });
  }

  private resolveHostConnId(ws: WebSocket, tags: string[]): string | undefined {
    const hostTag = tags.find((tag) => tag.startsWith("h:"));
    if (hostTag) {
      return hostTag.slice(2);
    }

    const attached = ws.deserializeAttachment() as { role?: string; connId?: string } | null;
    return attached?.role === "host-data" ? attached.connId : undefined;
  }

  private getPairedHostSockets(connId: string): WebSocket[] {
    const direct = this.state.getWebSockets(`h:${connId}`);
    if (direct.length > 0) {
      return direct;
    }

    return this.state.getWebSockets("host-standby").filter((sock) => {
      const meta = sock.deserializeAttachment() as { role?: string; connId?: string } | null;
      return meta?.role === "host-data" && meta?.connId === connId;
    });
  }

  async webSocketMessage(ws: WebSocket, message: string | ArrayBuffer): Promise<void> {
    const tags = this.state.getTags(ws);

    if (tags.includes("control")) {
      return;
    }

    const size = typeof message === "string" ? message.length : message.byteLength;

    if (size > MAX_RELAY_FRAME_BYTES) {
      ws.close(1009, "message too large");

      return;
    }

    const clientTag = tags.find((tag) => tag.startsWith("c:"));

    if (clientTag) {
      const connId = clientTag.slice(2);

      for (const peer of this.getPairedHostSockets(connId)) {
        peer.send(message);
      }

      return;
    }

    const hostConnId = this.resolveHostConnId(ws, tags);

    if (hostConnId) {
      for (const peer of this.state.getWebSockets(`c:${hostConnId}`)) {
        peer.send(message);
      }
    }
  }

  async webSocketClose(ws: WebSocket, code: number, reason: string): Promise<void> {
    await this.cleanupSocket(ws, code, reason);
  }

  async webSocketError(ws: WebSocket): Promise<void> {
    await this.cleanupSocket(ws, 1011, "relay socket error");
  }

  async alarm(): Promise<void> {
    const now = Date.now();
    const pending = (await this.state.storage.get<PendingClientEntry[]>("pending")) ?? [];
    const remaining: PendingClientEntry[] = [];

    for (const entry of pending) {
      if (entry.expiresAtMs <= now) {
        const hasHost = this.state.getWebSockets(`h:${entry.connId}`).length > 0;

        if (!hasHost) {
          for (const client of this.state.getWebSockets(`c:${entry.connId}`)) {
            try {
              client.close(CLOSE_HOST_OFFLINE, "accept timeout");
            } catch {
              // Ignore close error.
            }
          }
        }
      } else {
        remaining.push(entry);
      }
    }

    await this.state.storage.put("pending", remaining);

    if (remaining.length > 0) {
      const nextAlarm = Math.min(...remaining.map((entry) => entry.expiresAtMs));

      await this.state.storage.setAlarm(nextAlarm);
    }
  }

  private async cleanupSocket(ws: WebSocket, code: number, reason: string): Promise<void> {
    const tags = this.state.getTags(ws);

    if (tags.includes("control")) {
      const remainingControls = this.state.getWebSockets("control").filter((sock) => sock !== ws);

      if (remainingControls.length === 0) {
        const presence = await this.state.storage.get<HostPresenceMeta>("presence");

        if (presence) {
          await this.notifyOwnerOffline(presence.owner, presence.hostId);
        }
      }

      return;
    }

    const forwardCode = code >= 1000 && code <= 4999 && code !== 1005 && code !== 1006 ? code : 1000;

    const clientTag = tags.find((tag) => tag.startsWith("c:"));

    if (clientTag) {
      const connId = clientTag.slice(2);

      await this.removePending(connId);

      for (const peer of this.getPairedHostSockets(connId)) {
        try {
          peer.close(forwardCode, reason);
        } catch {
          // Ignore close race.
        }
      }

      return;
    }

    const hostConnId = this.resolveHostConnId(ws, tags);

    if (hostConnId) {
      for (const peer of this.state.getWebSockets(`c:${hostConnId}`)) {
        try {
          peer.close(forwardCode, reason);
        } catch {
          // Ignore close race.
        }
      }
    }
  }

  private async recordPending(connId: string, expiresAtMs: number): Promise<void> {
    const pending = (await this.state.storage.get<PendingClientEntry[]>("pending")) ?? [];

    pending.push({ connId, expiresAtMs });

    await this.state.storage.put("pending", pending);

    const nextAlarm = Math.min(...pending.map((entry) => entry.expiresAtMs));
    const currentAlarm = await this.state.storage.getAlarm();

    if (currentAlarm === null || nextAlarm < currentAlarm) {
      await this.state.storage.setAlarm(nextAlarm);
    }
  }

  private async removePending(connId: string): Promise<void> {
    const pending = (await this.state.storage.get<PendingClientEntry[]>("pending")) ?? [];
    const filtered = pending.filter((entry) => entry.connId !== connId);

    if (filtered.length !== pending.length) {
      await this.state.storage.put("pending", filtered);
    }
  }

  private async notifyOwnerOnline(owner: string, entry: OnlineHostEntry): Promise<void> {
    try {
      const stub = this.env.OWNER_DIRECTORY.get(this.env.OWNER_DIRECTORY.idFromName(owner));
      await stub.fetch("https://owner-directory.internal/online", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(entry),
      });
    } catch {
      // Directory update failure must never block host control connections.
    }
  }

  private async notifyOwnerOffline(owner: string, hostId: string): Promise<void> {
    try {
      const stub = this.env.OWNER_DIRECTORY.get(this.env.OWNER_DIRECTORY.idFromName(owner));
      await stub.fetch("https://owner-directory.internal/offline", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ hostId }),
      });
    } catch {
      // Best-effort offline notification.
    }
  }
}
