#!/usr/bin/env bash
# Pulls the VPS recordings + analytics samples to the local machine.
# The recordings are the project's evidence — the code lives on GitHub,
# but these files exist nowhere else. Run after each match day.
set -euo pipefail

VPS="root@144.91.101.159"
DEST="$(dirname "$0")/../recordings"

rsync -az "$VPS:~/world_cup/recordings/" "$DEST/"
echo "Backup OK → $DEST ($(du -sh "$DEST" | cut -f1))"
