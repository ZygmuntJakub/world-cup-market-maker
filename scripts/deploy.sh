#!/usr/bin/env bash
# Deploy world_cup bot to VPS: rebuild the shared binary, keep the recorder
# running untouched, and (re)start the live market-maker + dashboard.
# Usage: bash scripts/deploy.sh
set -euo pipefail

VPS="root@144.91.101.159"
REMOTE_DIR="~/world_cup"

echo "==> Building dashboard locally (VPS has no node)..."
(cd "$(dirname "$0")/../dashboard" && npm install --silent && npm run build)

echo "==> Syncing source to $VPS..."
rsync -avz --progress \
  --exclude="target/" \
  --exclude="recordings/*.ndjson" \
  --exclude=".git/" \
  --exclude="scripts/node_modules/" \
  --exclude="scripts/txline-tokens.toml" \
  --exclude="notary-keypair.json" \
  --exclude="dashboard/node_modules/" \
  /Users/jakubzygmunt/world_cup/ \
  "$VPS:$REMOTE_DIR/"

echo "==> Building on VPS (safe: rebuilding in place does not affect the"
echo "    already-running txline-recorder process — Unix keeps serving the"
echo "    old inode to it until it's next restarted)..."
ssh "$VPS" bash <<'REMOTE'
set -euo pipefail
source "$HOME/.cargo/env"
cd ~/world_cup
echo "Building bot (this takes a few minutes on first run)..."
cargo build --release -p bot
echo "Build OK: $(./target/release/bot --version 2>/dev/null || echo 'bot binary ready')"
REMOTE

echo "==> Installing systemd services..."
ssh "$VPS" bash <<'REMOTE'
set -euo pipefail
mkdir -p ~/world_cup/recordings

# Recorder: only install if missing. Never touch it if it's already running
# — it's been capturing the tournament since day one and must not restart.
if [ ! -f /etc/systemd/system/txline-recorder.service ]; then
cat > /etc/systemd/system/txline-recorder.service <<'SERVICE'
[Unit]
Description=TxLINE SSE Recorder
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=root
WorkingDirectory=/root/world_cup
ExecStart=/root/world_cup/target/release/bot \
  --record /root/world_cup/recordings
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
  echo "txline-recorder installed and started (was not previously running)."
else
  echo "txline-recorder already installed — left untouched, not restarted."
fi

# Live market maker + dashboard. Runs in --tail mode: it does NOT open its
# own TxLINE SSE connections (TxLINE limits those per source IP, and the
# recorder already holds the odds/scores connections for this VPS) — it
# tails the recorder's NDJSON output files instead, like `tail -f`.
cat > /etc/systemd/system/txline-bot.service <<'SERVICE'
[Unit]
Description=World Cup Market Maker (live bot + dashboard, tails the recorder)
After=network-online.target txline-recorder.service
Wants=network-online.target

[Service]
Type=simple
User=root
WorkingDirectory=/root/world_cup
# Any restart (crash, reboot, watchdog) must land in a fully rebuilt, correct
# state rather than resuming from stale offsets — capital/history are derived
# purely from replayed events and are silently wrong if resume skips past
# already-finalized matches. A clean rebuild is fast enough to always prefer.
ExecStartPre=/usr/bin/rm -f /root/world_cup/recordings/.tail-state.json /root/world_cup/recordings/.match-state.json
ExecStart=/root/world_cup/target/release/bot --tail /root/world_cup/recordings --config /root/world_cup/config.toml
Restart=on-failure
RestartSec=10
StandardOutput=journal
StandardError=journal
SyslogIdentifier=txline-bot

[Install]
WantedBy=multi-user.target
SERVICE

# Watchdog: the bot once froze in a lock cycle while systemd still saw it
# "active" — a liveness probe restarts it if /health stops answering.
cat > /etc/systemd/system/txline-bot-watchdog.service <<'SERVICE'
[Unit]
Description=Restart txline-bot if /health stops responding

[Service]
Type=oneshot
ExecStart=/bin/bash -c 'curl -sf -m 10 http://localhost:3000/health > /dev/null || (echo "health check failed — restarting txline-bot"; systemctl restart txline-bot)'
SERVICE

cat > /etc/systemd/system/txline-bot-watchdog.timer <<'SERVICE'
[Unit]
Description=txline-bot liveness probe every 2 minutes

[Timer]
OnBootSec=2min
OnUnitActiveSec=2min

[Install]
WantedBy=timers.target
SERVICE

systemctl daemon-reload
systemctl enable txline-bot
systemctl enable --now txline-bot-watchdog.timer
systemctl restart txline-bot
sleep 2
echo
echo "=== txline-recorder ==="
systemctl status txline-recorder --no-pager | head -5
echo
echo "=== txline-bot ==="
systemctl status txline-bot --no-pager | head -8
REMOTE

echo ""
echo "✅ Done."
echo ""
echo "Dashboard:  http://144.91.101.159:3000/"
echo "API:        http://144.91.101.159:3000/health"
echo ""
echo "Useful commands:"
echo "  ssh $VPS 'journalctl -u txline-recorder -f'   # recorder logs (untouched, still running)"
echo "  ssh $VPS 'journalctl -u txline-bot -f'         # live bot logs"
echo "  ssh $VPS 'ls -lh ~/world_cup/recordings/'      # check recorded files"
