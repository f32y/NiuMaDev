# NiuMaDev Web Remote PWA (`https://nmd.f32.io`)

End-to-end encrypted Web Remote Control Progressive Web App for NiuMaDev v3, deployed to **Cloudflare Workers Static Assets** via the Cloudflare CLI (`cf`) with dual **LAN + Cloudflare Relay** connectivity.

## Architecture

- **Shared Rust → WASM Core (`crates/web_core`)**: Reuses `nmd_remote_core` and `nmd_protocol` directly in the browser for Noise `IK` / `IKpsk1` cryptography, length-prefixed framing & binary chunking, `PairingUri` parsing, `ChatViewReplica` incremental patch & row grouping, and `imara-diff` computation.
- **4-Tier Happy Eyeballs Connection Strategy**:
  1. **LAN WebTransport (HTTP/3 QUIC)** over UDP on the desktop's `lan_port` using 13-day ECDSA P-256 certificates verified via W3C `serverCertificateHashes` (with overlapping dual-hash pre-rotation at Day 7/Day 12). Works from `https://nmd.f32.io` with zero Mixed Content and zero external network dependency.
  2. **LAN Direct WebSocket (`ws://<ip>:<port>/v3`)** leveraging Chromium Local Network Access (LNA) Mixed Content exemption for raw private IP literals and loopback.
  3. **Custom LAN WSS URLs (`lan_wss_urls`)** such as Tailscale Serve or reverse proxies.
  4. **Cloudflare Relay (`wss://.../v3/client/{hostId}`)** via stateless 30-second user-scoped HMAC tickets (`POST /v3/ticket` → `Sec-WebSocket-Protocol: nmd.v3, nmd-ticket.<ticket>`), with automatic 120s / network-change upgrade back to LAN.
- **Zero-Trust Key Vault**: Static X25519 identity key wrapped by a non-extractable WebCrypto AES-GCM KEK stored in IndexedDB (`nmd_remote_v3`), plus optional ephemeral Guest Mode (memory only).
- **Offline-First PWA**: Workbox precaches the App Shell and `nmd_web_core_bg.wasm` so installed PWAs can boot and control LAN desktops completely offline.

## Local Development

### Prerequisites

- Rust toolchain (`rust-toolchain.toml`) with `wasm32-unknown-unknown` target:
  ```bash
  rustup target add wasm32-unknown-unknown
  cargo install --locked wasm-bindgen-cli --version 0.2.130
  ```
- Node.js 24+ and pnpm 12+.

### 1. Build the WASM bridge

```bash
# macOS / Linux
bash scripts/build-web-core.sh

# Windows PowerShell
pwsh -File scripts/build-web-core.ps1
```

### 2. Run the Vite dev server

```bash
cd web
pnpm install
pnpm dev
```

### 3. Typecheck, test, build, and dry-run validate

```bash
cd web
pnpm typecheck
pnpm test
pnpm build
pnpm run cf:check
```

## Deployment (`cf`)

### 1. Upgrade the Cloudflare Relay Worker

Ensure `infra/cloudflare/relay/cloudflare.config.ts` includes your custom origin in `CORS_ORIGINS` (defaults to `https://nmd.f32.io`) and deploys the `UserQuota: { state: "deleted" }` Durable Object lifecycle change:

```bash
cd infra/cloudflare
pnpm install
cd relay
cf deploy
```

### 2. Deploy the Web PWA (`https://nmd.f32.io`)

`web/cloudflare.config.ts` configures `niumadev-web` with custom domain `nmd.f32.io` and SPA asset routing (`notFoundHandling: "single-page-application"`).

- **Manual deploy**:
  ```bash
  cd web
  pnpm build
  cf deploy ./dist
  ```
- **CI/CD**: Add repository secrets `CLOUDFLARE_API_TOKEN` (Workers Scripts & Custom Domains edit permissions) and `CLOUDFLARE_ACCOUNT_ID`. Pushing to `main` runs `.github/workflows/web-deploy.yml` (`cf deploy ./dist`), and PRs run `cf deploy ./dist --dry-run` (plus `cf previews deploy ./dist` when secrets are configured).
