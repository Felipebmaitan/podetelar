#!/usr/bin/env bash
set -euo pipefail

# The tree ID includes names and modes, including files matched by COPY globs.
tree=$(git rev-parse HEAD:deploy/livekit-usage)
mapfile -t images < <(awk 'toupper($1) == "FROM" {print $2}' deploy/livekit-usage/Dockerfile)
[[ ${#images[@]} == 2 ]] || exit 0
key="livekit-v2-$tree"
for image in "${images[@]}"; do
  digest=$(docker buildx imagetools inspect "$image" --format '{{.Manifest.Digest}}') || exit 0
  [[ "$digest" =~ ^sha256:[0-9a-f]{64}$ ]] || exit 0
  key+="-${digest#sha256:}"
done
echo "key=$key" >> "$GITHUB_OUTPUT"
