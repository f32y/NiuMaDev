# NiuMaDev v3 Self-Hosted VPS Relay (x86_64 Linux + systemd + Caddy)

Protocol-compatible, zero-knowledge WebSocket relay (`nmd-relay-server`) designed to run alongside the Cloudflare Worker Relay in dual-relay mode:

- **VPS Relay**: handles low-latency WebSocket data/control relaying (`/health`, `/v3/ticket`, `/v3/host/{id}`, `/v3/host/{id}/accept/{connId}`, `/v3/client/{id}`).
- **Cloudflare Worker Relay**: acts as automatic fallback relay and handles APNs / Web Push notifications (`/v3/push`, `/v3/webpush/*`). This VPS server returns `501` on push routes and advertises `capabilities: { webpush: false, apns: false }` on `/health` so Web & iOS clients automatically select the Cloudflare Worker for push registration.

## 1. Build Linux x86_64 Binary

### Option A: Build directly on the x86_64 Linux VPS
```bash
cargo build --release -p nmd_relay_server
sudo install -m 0755 target/release/nmd-relay-server /usr/local/bin/nmd-relay-server
```

### Option B: Cross-compile from Windows/macOS using Docker or `cargo-zigbuild`
```bash
# With cargo-zigbuild (recommended):
rustup target add x86_64-unknown-linux-gnu
cargo zigbuild --release -p nmd_relay_server --target x86_64-unknown-linux-gnu.2.31
scp target/x86_64-unknown-linux-gnu/release/nmd-relay-server root@<VPS_IP>:/usr/local/bin/nmd-relay-server
```

## 2. Export Shared Access Keys (Same Keys as Cloudflare Worker)

On your local machine, export the SHA-256 hashed access key map from your existing key file:

```bash
python scripts/manage-access-keys.py --file .secrets/relay-keys.json --export-hashed access_keys.json
scp access_keys.json root@<VPS_IP>:/etc/nmd-relay/access_keys.json
```

Whenever you add/remove users later, re-upload `access_keys.json` and hot-reload without dropping active WebSocket connections:

```bash
sudo systemctl reload nmd-relay
```

## 3. Configure systemd & Kernel BBR on the VPS

```bash
sudo useradd --system --no-create-home --shell /usr/sbin/nologin nmd-relay
sudo mkdir -p /etc/nmd-relay /var/lib/nmd-relay
sudo chown -R nmd-relay:nmd-relay /etc/nmd-relay /var/lib/nmd-relay
sudo chmod 700 /etc/nmd-relay /var/lib/nmd-relay

# Copy config files from infra/vps-relay/
sudo cp env.example /etc/nmd-relay/env
sudo chmod 600 /etc/nmd-relay/env /etc/nmd-relay/access_keys.json
sudo chown nmd-relay:nmd-relay /etc/nmd-relay/env /etc/nmd-relay/access_keys.json

sudo cp nmd-relay.service /etc/systemd/system/nmd-relay.service
sudo cp 99-nmd-relay-bbr.conf /etc/sysctl.d/99-nmd-relay-bbr.conf
sudo sysctl --system

sudo systemctl daemon-reload
sudo systemctl enable --now nmd-relay
sudo systemctl status nmd-relay
```

## 4. Configure DNS & Caddy (HTTPS / WSS)

1. Point a dedicated subdomain (e.g. `relay-vps.yourdomain.com`) `A` / `AAAA` directly to your VPS IP.
   - **Important**: If DNS is hosted on Cloudflare, set the record to **DNS Only (grey cloud)**. Never enable the orange proxy cloud or share the exact same hostname with the Cloudflare Worker via round-robin DNS.
2. Open inbound firewall ports **80/TCP** and **443/TCP** only (keep `8787` bound to `127.0.0.1` and closed externally).
3. Install Caddy and configure `/etc/caddy/Caddyfile` using `infra/vps-relay/Caddyfile`, then reload Caddy:
   ```bash
   sudo systemctl reload caddy
   ```
4. Verify health:
   ```bash
   curl -s https://relay-vps.yourdomain.com/health
   # {"capabilities":{"apns":false,"webpush":false},"ok":true,"version":3}
   ```

## 5. Configure Dual Relay in NiuMaDev Desktop

In **Settings › Remote**:
- **Primary Relay URL**: `https://relay-vps.yourdomain.com`
- **Fallback Relay URL**: `https://nmd-relay.f32.io`
- **Access Key**: your existing access key (shared across both relays)

Already-paired Web and iOS clients automatically receive both relay URLs on their next connection.
