# NiuMaDev v3 Cloudflare Relay & Push Gateway

Zero-knowledge WebSocket relay and APNs push gateway deployed on Cloudflare Workers (SQLite Durable Objects, free-plan compatible).

## Endpoints

- `GET /health` — Health check (`{ ok: true, version: 3 }`)
- `GET /v3/host/{hostId}` — Persistent host control WebSocket (`Authorization: Bearer <accessKey>`, `X-Host-Token: <token>`)
- `GET /v3/host/{hostId}/accept/{connId}` — Per-client host data WebSocket
- `GET /v3/client/{hostId}` — Per-client data WebSocket (`Authorization: Bearer <accessKey>`)
- `POST /v3/push` — APNs push forwarding for ChaCha20-Poly1305 sealed payloads (optionally restricted to `PUSH_HOST`)

## Secrets

Configure secrets with `wrangler secret put`:

- `ACCESS_KEYS` — JSON object mapping user names to SHA-256 hex digests of access keys, e.g. `{"alice":"<sha256-hex>"}`
- `APNS_KEY` — Contents of Apple `.p8` APNs Auth Key
- `APNS_KEY_ID` — 10-character Apple Key ID
- `APNS_TEAM_ID` — 10-character Apple Team ID
- `APNS_TOPIC` — iOS app bundle ID (e.g. `io.f32.NiuMaDevMobile`)
- `PUSH_HOST` *(optional)* — Custom hostname allowed to accept `POST /v3/push`
