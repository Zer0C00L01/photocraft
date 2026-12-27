# PhotoCraft Art Server Deployment

Production deployment assets for `apps/photocraft-art-server` (headless PhotoCraft HTTP + WebSocket backend for Jam 4 Apparel's customer Art Studio editor).

## Files
- `photocraft-art-server.service`: Hardened `systemd` unit file.
- `Caddyfile`: Automatic TLS + WebSocket reverse proxy for Caddy.
- `nginx.conf`: Alternative TLS + WebSocket reverse proxy for nginx.
- `install-ubuntu.sh`: Ubuntu 24.04 EC2 build & install script.

## Environment Variables
| Variable | Default | Description |
| --- | --- | --- |
| `ART_SERVER_BIND` | `0.0.0.0:8088` | Bind address (use `127.0.0.1:8088` behind Caddy/nginx) |
| `ART_SERVER_API_SECRET` | *(required)* | Server-to-server bearer token for `POST /v1/sessions` and export |
| `ART_SERVER_JWT_SECRET` | `ART_SERVER_API_SECRET` | HS256 signing secret for customer-scoped WebSocket JWTs |
| `ART_SERVER_FONTS_DIR` | *(none)* | Local directory of private TTF/OTF fonts (strictly server-side) |
| `ALLOWED_ORIGINS` | *(empty)* | Comma-separated strict CORS origin allowlist |
| `MAX_SESSIONS` | `32` | Maximum concurrent active editing sessions |
| `SESSION_TTL_SECS` | `1800` | Idle session TTL in seconds |
| `MAX_PAYLOAD_BYTES` | `12582912` | Max HTTP body / SVG size (12 MiB) |
| `PREVIEW_MAX_DIM` | `1000` | Max preview PNG dimension in pixels |
| `DEBOUNCE_MS` | `80` | Debounce delay for rapid WebSocket edits |
| `ART_SERVER_LOG_JSON` | `false` | Emit structured JSON logs when `true` |
