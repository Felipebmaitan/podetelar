#!/usr/bin/env bash
set -euo pipefail

if [[ "$SFU_CACHE_HIT" == true ]] && docker load -i "$RUNNER_TEMP/livekit.tar"; then
  docker compose build app
  docker compose up --no-build -d --wait
else
  docker compose up --build -d --wait
  docker save -o "$RUNNER_TEMP/livekit.tar" "$(docker compose config --images livekit)"
fi
