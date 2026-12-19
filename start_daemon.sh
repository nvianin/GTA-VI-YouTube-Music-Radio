#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
SCRIPT="daemon/yt_music_daemon.py"
[[ -f "$SCRIPT" ]] || SCRIPT="yt_music_daemon.py"
exec python3 -u "$SCRIPT" "$@"
