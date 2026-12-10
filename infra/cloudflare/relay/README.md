# NiuMaDev v3 Cloudflare Relay & Push Gateway

Zero-knowledge WebSocket relay and APNs push gateway deployed on Cloudflare Workers (SQLite Durable Objects, free-plan compatible) using the Cloudflare CLI (`cf`).

## Endpoints

- `GET /health` — Health check (`{ ok: true, version: 3 }`, CORS-enabled)
- `POST /v3/ticket` — Issue a 30-second user-scoped HMAC ticket (`Authorization: Bearer <accessKey>`, CORS-enabled) for browser WebSocket upgrades
- `GET /v3/host/{hostId}` — Persistent host control WebSocket (`Authorization: Bearer <accessKey>`, `X-Host-Token: <token>`)
- `GET /v3/host/{hostId}/accept/{connId}` — Per-client host data WebSocket
- `GET /v3/client/{hostId}` — Per-client data WebSocket (`Authorization: Bearer <accessKey>` or browser `Sec-WebSocket-Protocol: nmd.v3, nmd-ticket.<ticket>`)
- `POST /v3/push` — APNs push forwarding for ChaCha20-Poly1305 sealed payloads (optionally restricted to `PUSH_HOST`)
- `GET /v3/webpush/vapid-key` — Public VAPID ECDSA P-256 key (`{ publicKey }`, CORS-enabled) for browser `PushManager.subscribe()`
- `POST /v3/webpush` — Bearer-authenticated Web Push gateway (RFC 8291 `aes128gcm` + RFC 8292 VAPID) forwarding ChaCha20-Poly1305 sealed payloads to browser push services

## Variables & Secrets

Configure plain vars in `cloudflare.config.ts`:

- `CORS_ORIGINS` — Comma-separated allowed browser origins (default `https://nmd.f32.io`)

Configure secrets with `cf workers secrets update <NAME> --worker niumadev-relay --text <VALUE>` (or `cf deploy --secrets-file <PATH>`):

- `ACCESS_KEYS` — JSON object mapping user names to SHA-256 hex digests of access keys, e.g. `{"alice":"<sha256-hex>"}`
- `TICKET_SECRET` *(optional)* — Dedicated HMAC signing secret for `/v3/ticket` (falls back to a hash derived from `ACCESS_KEYS`)
- `APNS_KEY` — Contents of Apple `.p8` APNs Auth Key
- `APNS_KEY_ID` — 10-character Apple Key ID
- `APNS_TEAM_ID` — 10-character Apple Team ID
- `APNS_TOPIC` — iOS app bundle ID (e.g. `io.f32.NiuMaDevMobile`)
- `PUSH_HOST` *(optional)* — Custom hostname allowed to accept `POST /v3/push`
- `VAPID_PUBLIC_KEY` *(optional)* — Base64URL-encoded 65-byte uncompressed P-256 VAPID public key for Web Push
- `VAPID_PRIVATE_KEY` *(optional)* — Base64URL-encoded 32-byte P-256 VAPID private scalar (`d`) for Web Push
- `VAPID_SUBJECT` *(optional)* — VAPID contact URI (default `https://nmd.f32.io`)

## Build & Deploy

```bash
# From infra/cloudflare
pnpm install

# From infra/cloudflare/relay
cf build
cf deploy --dry-run
cf deploy
```
