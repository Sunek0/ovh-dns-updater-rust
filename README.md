# OVH DNS Updater Rust

[![Build](https://img.shields.io/github/actions/workflow/status/Sunek0/ovh-dns-updater-rust/image.yml?branch=main)](https://github.com/Sunek0/ovh-dns-updater-rust/actions)
[![Version](https://img.shields.io/github/v/tag/Sunek0/ovh-dns-updater-rust)](https://github.com/Sunek0/ovh-dns-updater-rust/tags)
[![Image size](https://img.shields.io/docker/image-size/suneko/ovh-dns-updater-rust/latest)](https://hub.docker.com/r/suneko/ovh-dns-updater-rust)
[![License](https://img.shields.io/github/license/Sunek0/ovh-dns-updater-rust)](LICENSE)

A lightweight dynamic DNS updater for OVH accounts. It monitors your public IP address and automatically updates the OVH DNS A records you choose. It is a single static binary that uses around 3 MB of RAM and never writes to disk.

## Features

- **Multi-Account**: Manage different OVH accounts, each with its own credentials and token, from a single instance.
- **Resilient IP Detection**: Rotates between providers (`ipify.org`, `ifconfig.me`, `icanhazip.com`), so detection works even if some of them are down.
- **Record Safety**: Only updates existing `A` records of the subdomains you configure. It never creates records or zones. IPv6 (`AAAA`) is not supported.
- **Smart Sync**:
  - **Background Scheduler**: Periodically checks and updates records (default: every 10 minutes).
  - **On-Demand API**: Trigger updates via REST API.
  - **Router-Friendly URLs**: Trigger updates with a plain GET request and a token in the path.
- **Web Status UI**: Live status, per-record values, IP provider health and a filterable event history.
- **Feature Toggles**: Enable or disable the scheduler, the API and the web UI independently.
- **Small Images**: `linux/amd64` and `linux/arm64`, under 2 MB compressed, running as an unprivileged user.

## Quick Start

1. Create OVH API credentials at <https://api.ovh.com/createToken/> with these rights:
   - `GET /domain/zone/*`
   - `PUT /domain/zone/*`
   - `POST /domain/zone/*/refresh`
2. Generate an API key. It protects the web UI and the API:
   ```bash
   openssl rand -hex 32
   ```
3. Create `config/local.yml`:
   ```yaml
   security:
     apiKey: 'the-key-you-generated'

   accounts:
     - id: 'personal'
       credentials:
         endpoint: 'ovh-eu'
         appKey: '...'
         appSecret: '...'
         consumerKey: '...'
       domains:
         - name: 'example.com'
           subdomains: ['@', 'vpn', 'cloud']
   ```
4. Install it with [Docker](#docker), [Docker Compose](#docker-compose) or as a [MikroTik container](#mikrotik-container).

The `A` records must already exist in OVH.

## Installation

The same image is published in two registries:

| Registry | Image |
| :--- | :--- |
| Docker Hub | `suneko/ovh-dns-updater-rust` |
| GitHub Container Registry | `ghcr.io/sunek0/ovh-dns-updater-rust` |

Available tags are `latest`, `X.Y` and `X.Y.Z`.

The container reads its configuration from `/config` and runs as user `65532`, which needs read access to `local.yml`.

### Docker

```bash
docker run -d \
  --name ovh-dns-updater \
  --restart unless-stopped \
  -p 3000:3000 \
  -v "$PWD/config:/config:ro" \
  suneko/ovh-dns-updater-rust:latest
```

Open `http://localhost:3000` and enter your API key. To see the logs:

```bash
docker logs -f ovh-dns-updater
```

### Docker Compose

```yaml
services:
  ovh-dns-updater:
    image: suneko/ovh-dns-updater-rust:latest
    container_name: ovh-dns-updater
    restart: unless-stopped
    ports:
      - "3000:3000"
    volumes:
      - ./config:/config:ro
    # Optional hardening: the service needs no capabilities and writes nothing to disk.
    read_only: true
    cap_drop:
      - ALL
    security_opt:
      - no-new-privileges:true
```

```bash
docker compose up -d
```

To update:

```bash
docker compose pull && docker compose up -d
```

### MikroTik Container

Requires RouterOS 7 on an arm64 or x86 device, with the `container` package installed. These commands follow the [current RouterOS manual](https://manual.mikrotik.com/docs/containers/); some parameter names differ in older versions.

1. Enable containers. RouterOS asks you to confirm within 5 minutes by pressing the reset or mode button, or by power-cycling the device:
   ```routeros
   /system/device-mode/update container=yes
   ```
2. Create a network for the container. Pick another range if `172.17.0.0/24` is already in use:
   ```routeros
   /interface/veth/add name=veth-ddns address=172.17.0.2/24 gateway=172.17.0.1
   /ip/address/add address=172.17.0.1/24 interface=veth-ddns
   /ip/firewall/nat/add chain=srcnat action=masquerade src-address=172.17.0.0/24
   ```
3. Upload `local.yml` to a directory on the router, for example with SFTP. RouterOS mounts directories, not single files:
   ```text
   sftp admin@192.168.88.1
   sftp> mkdir ddns
   sftp> put config/local.yml ddns/local.yml
   ```
4. Create the container:
   ```routeros
   /container/mounts/add list=ddns src=ddns dst=/config mode=ro
   /container/add remote-image=ghcr.io/sunek0/ovh-dns-updater-rust:latest name=ddns \
       interface=veth-ddns root-dir=ddns-root mountlists=ddns logging=yes start-on-boot=yes \
       restart-policy=on-failure memory-max=33554432
   ```
5. When the download finishes, start it and check the log:
   ```routeros
   /container/start ddns
   /log/print where topics~"container"
   ```

The web UI is at `http://172.17.0.2:3000`. To update to the newest image:

```routeros
/container/update ddns
```

## Configuration

Configuration is merged from the [built-in defaults](config/default.yaml), `/config/local.yml` (or `local.yaml`) and, optionally, the `CONFIG_JSON` environment variable. Sections are merged key by key; lists are replaced as a whole.

It is validated at startup. Unknown keys and invalid values stop the process with an error that says where the problem is, without showing any value.

### Settings Overview

| Path | Description | Default |
| :--- | :--- | :--- |
| `server.port` | HTTP port | `3000` |
| `server.host` | Bind address | `0.0.0.0` |
| `server.logLevel` | `trace`, `debug`, `info`, `warn`, `error`, `fatal` or `silent` | `info` |
| `server.trustProxy` | Take the client IP from the last address in `X-Forwarded-For` (only behind a trusted proxy) | `false` |
| `security.apiKey` | Master key for the API and the UI (min 32 chars) | *required* |
| `security.allowLegacyGlobalAccountTokens` | Allow account tokens to sync every account | `false` |
| `security.allowInsecureIpProviders` | Allow `http://` IP providers | `false` |
| `scheduler.enabled` | Enable background checks | `true` |
| `scheduler.interval` | Seconds between checks (min 10) | `600` |
| `ondemand.enabled` | Enable the on-demand API | `true` |
| `ui.enabled` | Serve the web UI and its status API | `true` |
| `ui.historySize` | Events kept in memory | `500` |
| `ui.refreshSeconds` | Polling interval when live updates are unavailable | `10` |
| `ipProviders` | HTTPS URLs that return the public IP as plain text | ipify, ifconfig.me, icanhazip |

### Account Configuration

Each entry in `accounts` can have:

- `id`: Unique identifier.
- `enabled`: `true` by default.
- `token`: (Optional) Token for the [GET routes](#get-routes-token-in-the-path), limited to this account. At least 32 characters.
- `credentials`: OVH `endpoint` (`ovh-eu`, `ovh-ca`, `ovh-us`...), `appKey`, `appSecret` and `consumerKey`. `timeout` is optional, in milliseconds (default `30000`).
- `domains`: List of zones (`name`) and their `subdomains`. Use `@` for the root and `*` for the wildcard.
- `recordStrategy`: What to do when a subdomain has several `A` records:
  - `all` (default): update every record.
  - `single`: update only the first one.
  - `fail`: update none and report an error.

### Environment Variables

| Variable | Description | Default |
| :--- | :--- | :--- |
| `CONFIG_DIR` | Directory that contains `local.yml` | `/config` |
| `CONFIG_JSON` | JSON merged on top of the configuration file | — |
| `LOG_FORMAT` | `json` for JSON lines with a timestamp; plain text otherwise | text |

## Web UI

The UI is served at `/` and asks for the `security.apiKey`, which the browser keeps only for the current tab. It shows the current IP, the next check, every managed record and the event history, and updates live.

Status and history are kept in memory, so they start empty after a restart. OVH credentials are never sent to the browser.

Behind a reverse proxy, enable `server.trustProxy` so rate limits apply to the real client IP. Do not enable it if the service is directly exposed.

## API Reference

### Public Endpoints

- `GET /health`: Liveness check.
- `GET /api/public-ip`: Currently detected public IP.

### Management (requires `Authorization: Bearer <apiKey>`)

- `GET /api/status`: Full status.
- `GET /api/events?limit=&offset=&account=&domain=&type=`: Event history, newest first. `type` accepts `updated`, `unchanged`, `error` or `public_ip_changed`.
- `GET /api/stream`: Live status and events (Server-Sent Events). Accepts the same filters.
- `POST /api/sync`: Check and update all accounts.
- `POST /api/accounts/:id/sync`: Check and update one account.

### GET Routes (token in the path)

For routers and other devices that can only send GET requests. With the master `apiKey` they act on all accounts; with an account `token`, only on that account.

- `GET /api/:token/checkip`: Sync using the detected IP.
- `GET /api/:token/setip/:ip`: Sync using the given IP, which must be public. It is not remembered: the next scheduled check replaces it with the detected one.

### Rate Limiting

Sync routes and `/api/public-ip` allow 10 requests per minute per client IP. After 10 failed authentications in a minute, that IP gets `429` until the minute ends.

## Troubleshooting

| Message | Solution |
| :--- | :--- |
| `there is no local.yml in /config` | Check that the mounted directory contains `local.yml`. |
| `Cannot read /config/local.yml: Permission denied` | Give user `65532` read access to the file. |
| `IP provider failed` | Check the container's DNS, internet access and system clock. It is normal for a moment after a router boots; the service retries by itself. |
| `No A record in OVH` | Create the `A` record in OVH, and check that `domains[].name` is the exact zone name. |

## Development

Requires [Rust](https://rustup.rs/); the version is pinned in `rust-toolchain.toml`.

```bash
CONFIG_DIR=config cargo run                 # Run with config/local.yml
cargo test                                  # Run tests
cargo clippy --all-targets -- -D warnings   # Lint
cargo fmt --check                           # Check formatting
docker build -t ovh-dns-updater-rust .      # Build the image
```

## License

MIT
