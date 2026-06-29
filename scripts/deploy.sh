#!/usr/bin/env bash
# Deploy world_cup bot to VPS and start recording.
# Usage: bash scripts/deploy.sh
set -euo pipefail

VPS="root@144.91.101.159"
REMOTE_DIR="~/world_cup"

echo "==> Syncing source to $VPS..."
rsync -avz --progress \
  --exclude="target/" \
  --exclude="recordings/*.ndjson" \
  --exclude=".git/" \
  /Users/jakubzygmunt/world_cup/ \
  "$VPS:$REMOTE_DIR/"

echo "==> Setting up VPS..."
ssh "$VPS" bash <<'REMOTE'
set -euo pipefail

# Install Rust if missing
if ! command -v cargo &>/dev/null; then
  echo "Installing Rust..."
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable
  source "$HOME/.cargo/env"
fi
source "$HOME/.cargo/env"

cd ~/world_cup

# Create dirs
mkdir -p recordings

# Build release binary
echo "Building bot (this takes a few minutes on first run)..."
cargo build --release -p bot

echo "Build OK: $(./target/release/bot --version 2>/dev/null || echo 'bot binary ready')"
REMOTE

echo "==> Installing systemd service..."
ssh "$VPS" bash <<'REMOTE'
cat > /etc/systemd/system/txline-recorder.service <<'SERVICE'
[Unit]
Description=TxLINE SSE Recorder
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=root
WorkingDirectory=/root/world_cup
ExecStart=/bin/bash -c '/root/world_cup/target/release/bot \
  --record /root/world_cup/recordings/live_$(date +%%Y-%%m-%%d).ndjson'
Restart=on-failure
RestartSec=10
StandardOutput=journal
StandardError=journal
SyslogIdentifier=txline-recorder

[Install]
WantedBy=multi-user.target
SERVICE

systemctl daemon-reload
systemctl enable txline-recorder
systemctl restart txline-recorder
sleep 2
systemctl status txline-recorder --no-pager
REMOTE

echo ""
echo "✅ Done! Bot is recording on VPS."
echo ""
echo "Useful commands:"
echo "  ssh $VPS 'journalctl -u txline-recorder -f'          # live logs"
echo "  ssh $VPS 'ls -lh ~/world_cup/recordings/'            # check files"
echo "  ssh $VPS 'wc -l ~/world_cup/recordings/*.ndjson'     # event count"
