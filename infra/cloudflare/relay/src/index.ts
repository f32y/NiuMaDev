import { PushEnv, PushGateway } from "./push";

export { PushGateway };

export interface Env extends PushEnv {
  HOST_ROOM: DurableObjectNamespace;
  USER_QUOTA: DurableObjectNamespace;
  PUSH_GATEWAY: DurableObjectNamespace;
  ACCESS_KEYS?: string;
  PUSH_HOST?: string;
}

const HOST_ID_RE = /^[0-9a-hjkmnp-tv-z]{16}$/;
const CONN_ID_RE = /^[0-9a-f]{16}$/;
const MAX_RELAY_FRAME_BYTES = 128 * 1024;
const MAX_CLIENTS_PER_USER = 8;
const ACCEPT_TIMEOUT_MS = 15_000;
const IP_RATE_LIMIT_PER_MIN = 30;
const CLOSE_HOST_OFFLINE = 4404;
const CLOSE_RELAY_QUOTA = 4429;

const ipAttempts = new Map<string, number[]>();

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    const url = new URL(request.url);
    const path = url.pathname;

    if (path === "/health") {
      return Response.json({ ok: true, version: 3 });
    }

    if (path === "/v3/push") {
      if (env.PUSH_HOST && url.hostname !== env.PUSH_HOST) {
        return new Response("forbidden host", { status: 403 });
      }

      const stub = env.PUSH_GATEWAY.get(env.PUSH_GATEWAY.idFromName("apns"));

      return stub.fetch(request);
    }

    const clientIp = request.headers.get("cf-connecting-ip") ?? "unknown";

    if (!allowIpAttempt(clientIp)) {
      return new Response("too many requests", { status: 429 });
    }

    const user = await authenticateUser(request, env.ACCESS_KEYS);

    if (!user) {
      return new Response("unauthorized", { status: 401 });
    }

    const hostControlMatch = path.match(/^\/v3\/host\/([0-9a-hjkmnp-tv-z]{16})$/);

    if (hostControlMatch) {
      const hostId = hostControlMatch[1];

      return forwardToHostRoom(request, env, hostId, "host-control", user, undefined);
    }

    const hostAcceptMatch = path.match(/^\/v3\/host\/([0-9a-hjkmnp-tv-z]{16})\/accept\/([0-9a-f]{16})$/);

    if (hostAcceptMatch) {
      const hostId = hostAcceptMatch[1];
      const connId = hostAcceptMatch[2];

      return forwardToHostRoom(request, env, hostId, "host-accept", user, connId);
    }

    const clientMatch = path.match(/^\/v3\/client\/([0-9a-hjkmnp-tv-z]{16})$/);

    if (clientMatch) {
      const hostId = clientMatch[1];

      return forwardToHostRoom(request, env, hostId, "client", user, undefined);
    }

    return new Response("not found", { status: 404 });
  },
};

function forwardToHostRoom(
  request: Request,
  env: Env,
  hostId: string,
  role: string,
  user: string,
  connId: string | undefined,
): Promise<Response> {
  const headers = new Headers(request.headers);

  headers.set("x-relay-role", role);
  headers.set("x-relay-user", user);
  headers.set("x-relay-host-id", hostId);

  if (connId) {
    headers.set("x-relay-conn-id", connId);
  }

  const stub = env.HOST_ROOM.get(env.HOST_ROOM.idFromName(hostId));

  return stub.fetch(new Request(request.url, { method: request.method, headers }));
}

function allowIpAttempt(ip: string): boolean {
  const now = Date.now();
  const cutoff = now - 60_000;
  const list = (ipAttempts.get(ip) ?? []).filter((ts) => ts > cutoff);

  if (list.length >= IP_RATE_LIMIT_PER_MIN) {
    ipAttempts.set(ip, list);

    return false;
  }

  list.push(now);
  ipAttempts.set(ip, list);

  if (ipAttempts.size > 4096) {
    const oldest = ipAttempts.keys().next().value;

    if (oldest !== undefined) {
      ipAttempts.delete(oldest);
    }
  }

  return true;
}

async function authenticateUser(request: Request, rawKeys: string | undefined): Promise<string | null> {
  if (!rawKeys) {
    return null;
  }

  let table: Record<string, string>;

  try {
    table = JSON.parse(rawKeys) as Record<string, string>;
  } catch {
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

interface PendingClientEntry {
  connId: string;
  expiresAtMs: number;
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

    if (!HOST_ID_RE.test(hostId) || !user) {
      return new Response("bad request", { status: 400 });
    }

    if (role === "host-control") {
      return this.handleHostControl(request, user);
    }

    if (role === "host-accept") {
      if (!CONN_ID_RE.test(connId)) {
        return new Response("invalid conn id", { status: 400 });
      }

      return this.handleHostAccept(request, user, connId);
    }

    if (role === "client") {
      return this.handleClient(user, hostId);
    }

    return new Response("not found", { status: 404 });
  }

  private async handleHostControl(request: Request, user: string): Promise<Response> {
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

    await this.removePending(connId);

    for (const client of clientSocks) {
      try {
        client.send(JSON.stringify({ t: "open", id: connId }));
      } catch {
        // Ignore send race if client closed simultaneously.
      }
    }

    return new Response(null, { status: 101, webSocket: pair[0] });
  }

  private async handleClient(user: string, hostId: string): Promise<Response> {
    const binding = await this.state.storage.get<HostBinding>("binding");
    const controls = this.state.getWebSockets("control");
    const pair = new WebSocketPair();

    if (!binding || binding.owner !== user || controls.length === 0) {
      this.state.acceptWebSocket(pair[1], ["closing"]);
      pair[1].close(CLOSE_HOST_OFFLINE, "host offline");

      return new Response(null, { status: 101, webSocket: pair[0] });
    }

    const connId = randomConnId();
    const quotaAllowed = await this.claimQuota(user, hostId, connId);

    if (!quotaAllowed) {
      this.state.acceptWebSocket(pair[1], ["closing"]);
      pair[1].close(CLOSE_RELAY_QUOTA, "quota exceeded");

      return new Response(null, { status: 101, webSocket: pair[0] });
    }

    this.state.acceptWebSocket(pair[1], ["client-data", `c:${connId}`, `u:${user}`]);

    await this.recordPending(connId, Date.now() + ACCEPT_TIMEOUT_MS);

    try {
      controls[0].send(JSON.stringify({ t: "conn", id: connId }));
    } catch {
      pair[1].close(CLOSE_HOST_OFFLINE, "host unavailable");
      await this.releaseQuota(user, connId);
    }

    return new Response(null, { status: 101, webSocket: pair[0] });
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

      for (const peer of this.state.getWebSockets(`h:${connId}`)) {
        peer.send(message);
      }

      return;
    }

    const hostTag = tags.find((tag) => tag.startsWith("h:"));

    if (hostTag) {
      const connId = hostTag.slice(2);

      for (const peer of this.state.getWebSockets(`c:${connId}`)) {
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
    const forwardCode = code >= 1000 && code <= 4999 && code !== 1005 && code !== 1006 ? code : 1000;

    const clientTag = tags.find((tag) => tag.startsWith("c:"));
    const userTag = tags.find((tag) => tag.startsWith("u:"));

    if (clientTag) {
      const connId = clientTag.slice(2);

      await this.removePending(connId);

      if (userTag) {
        await this.releaseQuota(userTag.slice(2), connId);
      }

      for (const peer of this.state.getWebSockets(`h:${connId}`)) {
        try {
          peer.close(forwardCode, reason);
        } catch {
          // Ignore close race.
        }
      }

      return;
    }

    const hostTag = tags.find((tag) => tag.startsWith("h:"));

    if (hostTag) {
      const connId = hostTag.slice(2);

      for (const peer of this.state.getWebSockets(`c:${connId}`)) {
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
    await this.state.storage.setAlarm(Math.min(...pending.map((entry) => entry.expiresAtMs)));
  }

  private async removePending(connId: string): Promise<void> {
    const pending = (await this.state.storage.get<PendingClientEntry[]>("pending")) ?? [];
    const filtered = pending.filter((entry) => entry.connId !== connId);

    if (filtered.length !== pending.length) {
      await this.state.storage.put("pending", filtered);
    }
  }

  private async claimQuota(user: string, hostId: string, connId: string): Promise<boolean> {
    const quota = this.env.USER_QUOTA.get(this.env.USER_QUOTA.idFromName(user));
    const resp = await quota.fetch("https://quota/claim", {
      method: "POST",
      body: JSON.stringify({ hostId, connId }),
    });

    return resp.ok;
  }

  private async releaseQuota(user: string, connId: string): Promise<void> {
    const quota = this.env.USER_QUOTA.get(this.env.USER_QUOTA.idFromName(user));

    await quota.fetch("https://quota/release", {
      method: "POST",
      body: JSON.stringify({ connId }),
    });
  }
}

interface QuotaSlot {
  hostId: string;
  connId: string;
  createdAtMs: number;
}

export class UserQuota {
  private readonly state: DurableObjectState;

  constructor(state: DurableObjectState) {
    this.state = state;
  }

  async fetch(request: Request): Promise<Response> {
    const url = new URL(request.url);
    const body = (await request.json()) as { hostId?: string; connId?: string };
    const now = Date.now();
    const staleCutoff = now - 6 * 60 * 60 * 1000;
    const slots = ((await this.state.storage.get<QuotaSlot[]>("slots")) ?? []).filter(
      (slot) => slot.createdAtMs > staleCutoff,
    );

    if (url.pathname === "/claim" && body.hostId && body.connId) {
      if (slots.length >= MAX_CLIENTS_PER_USER) {
        await this.state.storage.put("slots", slots);

        return new Response("quota exceeded", { status: 429 });
      }

      slots.push({ hostId: body.hostId, connId: body.connId, createdAtMs: now });
      await this.state.storage.put("slots", slots);

      return new Response("ok", { status: 200 });
    }

    if (url.pathname === "/release" && body.connId) {
      const next = slots.filter((slot) => slot.connId !== body.connId);

      await this.state.storage.put("slots", next);

      return new Response("ok", { status: 200 });
    }

    return new Response("bad request", { status: 400 });
  }
}
