#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
exec python3 -u daemon/yt_music_daemon.py "$@"
