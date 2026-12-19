#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
for bin in "./gtavi-ytmusic-daemon" "./daemon/gtavi-ytmusic-daemon" "./daemon-rs/target/release/gtavi-ytmusic-daemon"; do
  if [[ -x "$bin" ]]; then
    exec "$bin" "$@"
  fi
done
SCRIPT="daemon/yt_music_daemon.py"
[[ -f "$SCRIPT" ]] || SCRIPT="yt_music_daemon.py"
exec python3 -u "$SCRIPT" "$@"
