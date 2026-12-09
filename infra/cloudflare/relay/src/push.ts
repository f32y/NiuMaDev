export interface PushEnv {
  APNS_KEY?: string;
  APNS_KEY_ID?: string;
  APNS_TEAM_ID?: string;
  APNS_TOPIC?: string;
}

interface PushRequestBody {
  token: string;
  environment: "sandbox" | "production";
  host: string;
  sealed: string;
  collapse?: string;
}

interface CachedJwt {
  token: string;
  expiresAtMs: number;
}

const MAX_BODY_BYTES = 8192;
const MAX_SEALED_B64_LEN = 3072;
const MAX_PUSHES_PER_MINUTE = 60;
const JWT_LIFETIME_MS = 50 * 60 * 1000;
const HEX_TOKEN_RE = /^[0-9a-fA-F]{64,200}$/;
const HOST_ID_RE = /^[0-9a-hjkmnp-tv-z]{16}$/;
const COLLAPSE_RE = /^[0-9A-Za-z_-]{1,64}$/;

export class PushGateway {
  private readonly state: DurableObjectState;
  private readonly env: PushEnv;
  private readonly rateWindows = new Map<string, number[]>();
  private signingKeyPromise: Promise<CryptoKey> | null = null;

  constructor(state: DurableObjectState, env: PushEnv) {
    this.state = state;
    this.env = env;
  }

  async fetch(request: Request): Promise<Response> {
    if (request.method !== "POST") {
      return new Response("method not allowed", { status: 405 });
    }

    if (!this.env.APNS_KEY || !this.env.APNS_KEY_ID || !this.env.APNS_TEAM_ID || !this.env.APNS_TOPIC) {
      return Response.json({ error: "apns_not_configured" }, { status: 501 });
    }

    const raw = await request.text();

    if (raw.length > MAX_BODY_BYTES) {
      return Response.json({ error: "payload_too_large" }, { status: 413 });
    }

    let body: PushRequestBody;

    try {
      body = JSON.parse(raw) as PushRequestBody;
    } catch {
      return Response.json({ error: "invalid_json" }, { status: 400 });
    }

    if (
      typeof body.token !== "string" ||
      !HEX_TOKEN_RE.test(body.token) ||
      (body.environment !== "sandbox" && body.environment !== "production") ||
      typeof body.host !== "string" ||
      !HOST_ID_RE.test(body.host) ||
      typeof body.sealed !== "string" ||
      body.sealed.length === 0 ||
      body.sealed.length > MAX_SEALED_B64_LEN
    ) {
      return Response.json({ error: "invalid_fields" }, { status: 400 });
    }

    if (body.collapse !== undefined && (typeof body.collapse !== "string" || !COLLAPSE_RE.test(body.collapse))) {
      return Response.json({ error: "invalid_collapse" }, { status: 400 });
    }

    if (!this.consumeRateLimit(body.token)) {
      return Response.json({ error: "rate_limited" }, { status: 429 });
    }

    return this.sendToApns(body, false);
  }

  private consumeRateLimit(deviceToken: string): boolean {
    const now = Date.now();
    const cutoff = now - 60_000;
    const history = (this.rateWindows.get(deviceToken) ?? []).filter((ts) => ts > cutoff);

    if (history.length >= MAX_PUSHES_PER_MINUTE) {
      this.rateWindows.set(deviceToken, history);

      return false;
    }

    history.push(now);
    this.rateWindows.set(deviceToken, history);

    if (this.rateWindows.size > 4096) {
      const oldestKey = this.rateWindows.keys().next().value;

      if (oldestKey !== undefined) {
        this.rateWindows.delete(oldestKey);
      }
    }

    return true;
  }

  private async sendToApns(body: PushRequestBody, forceRefreshJwt: boolean): Promise<Response> {
    const jwt = await this.getApnsJwt(forceRefreshJwt);
    const apnsOrigin =
      body.environment === "sandbox" ? "https://api.sandbox.push.apple.com" : "https://api.push.apple.com";

    const headers: Record<string, string> = {
      authorization: `bearer ${jwt}`,
      "apns-topic": this.env.APNS_TOPIC!,
      "apns-push-type": "alert",
      "apns-priority": "10",
      "content-type": "application/json",
    };

    if (body.collapse) {
      headers["apns-collapse-id"] = body.collapse;
    }

    const apnsBody = JSON.stringify({
      aps: {
        alert: {
          title: "NiuMaDev",
          body: "Agent update",
        },
        sound: "default",
        "mutable-content": 1,
      },
      h: body.host,
      s: body.sealed,
    });

    const resp = await fetch(`${apnsOrigin}/3/device/${body.token}`, {
      method: "POST",
      headers,
      body: apnsBody,
    });

    if (resp.status === 200) {
      return new Response(null, { status: 204 });
    }

    const errorText = await resp.text();

    if (
      !forceRefreshJwt &&
      resp.status === 403 &&
      (errorText.includes("ExpiredProviderToken") || errorText.includes("InvalidProviderToken"))
    ) {
      return this.sendToApns(body, true);
    }

    return new Response(errorText, {
      status: resp.status,
      headers: { "content-type": "application/json" },
    });
  }

  private async getApnsJwt(forceRefresh: boolean): Promise<string> {
    const now = Date.now();

    if (!forceRefresh) {
      const cached = await this.state.storage.get<CachedJwt>("apns_jwt");

      if (cached && cached.expiresAtMs > now + 60_000) {
        return cached.token;
      }
    }

    const header = base64UrlEncode(
      new TextEncoder().encode(
        JSON.stringify({
          alg: "ES256",
          kid: this.env.APNS_KEY_ID!,
        }),
      ),
    );

    const claims = base64UrlEncode(
      new TextEncoder().encode(
        JSON.stringify({
          iss: this.env.APNS_TEAM_ID!,
          iat: Math.floor(now / 1000),
        }),
      ),
    );

    const signingInput = `${header}.${claims}`;
    const key = await this.importSigningKey();
    const signature = await crypto.subtle.sign(
      { name: "ECDSA", hash: "SHA-256" },
      key,
      new TextEncoder().encode(signingInput),
    );

    const token = `${signingInput}.${base64UrlEncode(new Uint8Array(signature))}`;

    await this.state.storage.put("apns_jwt", {
      token,
      expiresAtMs: now + JWT_LIFETIME_MS,
    } satisfies CachedJwt);

    return token;
  }

  private importSigningKey(): Promise<CryptoKey> {
    if (!this.signingKeyPromise) {
      const pem = this.env.APNS_KEY!.replace(/-----BEGIN PRIVATE KEY-----/g, "")
        .replace(/-----END PRIVATE KEY-----/g, "")
        .replace(/\s+/g, "");
      const der = Uint8Array.from(atob(pem), (ch) => ch.charCodeAt(0));

      this.signingKeyPromise = crypto.subtle.importKey(
        "pkcs8",
        der,
        { name: "ECDSA", namedCurve: "P-256" },
        false,
        ["sign"],
      );
    }

    return this.signingKeyPromise;
  }
}

function base64UrlEncode(bytes: Uint8Array): string {
  let binary = "";

  for (let i = 0; i < bytes.length; i++) {
    binary += String.fromCharCode(bytes[i]);
  }

  return btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/g, "");
}
