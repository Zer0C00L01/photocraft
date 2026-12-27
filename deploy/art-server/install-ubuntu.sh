#!/usr/bin/env bash
set -euo pipefail

# Ubuntu 24.04 build & install script for photocraft-art-server (e.g. EC2 m7i.xlarge in us-east-2)
REPO_DIR="${REPO_DIR:-/opt/photocraft-art-server/repo}"
FONTS_DIR="${FONTS_DIR:-/opt/photocraft-art-server/fonts}"
ENV_FILE="/etc/photocraft-art-server/env"

sudo apt-get update
sudo apt-get install -y build-essential pkg-config libssl-dev git curl ca-certificates

if ! id -u photocraft >/dev/null 2>&1; then
  sudo useradd --system --home /opt/photocraft-art-server --shell /usr/sbin/nologin photocraft
fi

sudo mkdir -p /opt/photocraft-art-server "$FONTS_DIR" /etc/photocraft-art-server
sudo chown -R photocraft:photocraft /opt/photocraft-art-server

if ! command -v cargo >/dev/null 2>&1; then
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
  # shellcheck source=/dev/null
  source "$HOME/.cargo/env"
fi

if [ ! -d "$REPO_DIR/.git" ]; then
  sudo -u photocraft git clone https://github.com/Zer0C00L01/photocraft.git "$REPO_DIR"
else
  sudo -u photocraft git -C "$REPO_DIR" fetch origin main
  sudo -u photocraft git -C "$REPO_DIR" reset --hard origin/main
fi

cd "$REPO_DIR"
cargo build --release -p photocraft-art-server
sudo install -m 0755 target/release/photocraft-art-server /usr/local/bin/photocraft-art-server
sudo install -m 0644 deploy/art-server/photocraft-art-server.service /etc/systemd/system/photocraft-art-server.service

if [ ! -f "$ENV_FILE" ]; then
  sudo tee "$ENV_FILE" >/dev/null <<'EOF'
ART_SERVER_BIND=127.0.0.1:8088
ART_SERVER_API_SECRET=REPLACE_ME_WITH_STRONG_SECRET
ART_SERVER_JWT_SECRET=REPLACE_ME_WITH_STRONG_JWT_SECRET
ART_SERVER_FONTS_DIR=/opt/photocraft-art-server/fonts
ALLOWED_ORIGINS=https://www.jam4apparel.com,https://jam4apparel.com
MAX_SESSIONS=32
SESSION_TTL_SECS=1800
MAX_PAYLOAD_BYTES=12582912
PREVIEW_MAX_DIM=1000
DEBOUNCE_MS=80
ART_SERVER_LOG_JSON=true
EOF
  sudo chmod 0600 "$ENV_FILE"
  sudo chown photocraft:photocraft "$ENV_FILE"
  echo "Created $ENV_FILE — populate secrets before starting the service."
fi

sudo systemctl daemon-reload
sudo systemctl enable photocraft-art-server.service
echo "Install complete. Populate $ENV_FILE and fonts in $FONTS_DIR, then run:"
echo "  sudo systemctl restart photocraft-art-server.service"
echo "  curl -fsS http://127.0.0.1:8088/healthz"
