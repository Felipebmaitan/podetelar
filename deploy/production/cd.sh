#!/bin/bash
set -Eeuo pipefail
umask 077
root=/opt/podetelar
state=$root/shared
commit=${1:?Expected commit}
[[ "$commit" =~ ^[a-f0-9]{40}$ ]] || exit 1
release=$root/releases/$commit
[[ $(readlink -f "$root") == "$root" && $(readlink -f "$state") == "$state" ]] || exit 1
if [[ $# == 1 ]]; then
  # The legacy SSH receiver can stage reviewed source to upgrade its protocol.
  # This pass changes only the receiver. A second request activates the release.
  receiver=$root/cd/receive.py
  [[ -f "$receiver" && ! -L "$receiver" && -O "$receiver" ]] ||
    { echo 'Install the updated deployment receiver as its owner before deploying' >&2; exit 1; }
  temporary=$(mktemp "$receiver.XXXXXX")
  trap 'rm -f "$temporary"' EXIT
  cp -- "$release/deploy/production/cd-receive.py" "$temporary"
  chmod --reference="$receiver" "$temporary"
  mv -Tf -- "$temporary" "$receiver"
  echo 'Updated the restricted deployment receiver'
  exit 0
fi
[[ $# == 2 && "$2" == --turn-config-stdin ]] || exit 1
IFS= read -r turn_mode
case "$turn_mode" in
  set)
    IFS= read -r turn_id
    IFS= read -r turn_secret
    [[ "$turn_id" =~ ^[a-f0-9]{32}$ && "$turn_secret" =~ ^[a-f0-9]{64}$ ]] ||
      { echo 'Invalid Cloudflare TURN deployment credentials' >&2; exit 1; }
    ;;
  clear) ;;
  *) echo 'Invalid Cloudflare TURN deployment mode' >&2; exit 1 ;;
esac
[[ -f "$state/data/podetelar.db" && ! -L "$state/data/podetelar.db" ]] || exit 1
old=$(readlink -f "$root/current")
[[ "$old" == "$root/releases/"* ]] || exit 1
compose() { sudo -n docker compose --env-file "$state/.env" --env-file "$state/release.env" -f "$root/current/deploy/production/compose.yaml" "$@"; }
app=podetelar/app:$commit
build() { sudo -n env DOCKER_BUILDKIT=0 docker build --memory="$1" --cpu-period=100000 --cpu-quota=100000 "${@:2}"; }
require_running_image() {
  local service=$1 image=$2 running
  running=$(sudo -n docker inspect --format '{{.Image}}' "podetelar-production-$service-1")
  [[ "$running" == "$(sudo -n docker image inspect --format '{{.Id}}' "$image")" ]] ||
    { echo "Active $service image does not match its release tag" >&2; exit 1; }
}
if [[ "$old" == "$release" ]]; then
  # Reapplying credentials must leave the rollback image under its original tag.
  require_running_image app "$app"
else
  build 768m -t "$app" "$release"
fi
# Refuse stale download metadata before changing any running service or state.
sudo -n docker run --rm --network none --read-only \
  --mount "type=bind,source=$state/publisher,target=/publisher,readonly" \
  "$app" node --input-type=module -e \
  "import { loadPublisher } from './apps/server/dist/distribution.js'; await loadPublisher('/publisher');"
sfu_hash=$(cat "$release"/deploy/livekit-usage/{Dockerfile,stats.patch,usage_metrics.go,stream-policy.patch,stream_policy*.go,upload-quality.patch,upload_quality*.go} | sha256sum | cut -c1-40)
sfu=podetelar/livekit-usage:$sfu_hash
if [[ "$old" == "$release" ]]; then
  require_running_image livekit "$sfu"
elif ! sudo -n docker image inspect "$sfu" >/dev/null 2>&1; then
  build 1536m -f "$release/deploy/livekit-usage/Dockerfile" -t "$sfu" "$release"
fi
backup=$state/backups/cd-$commit-$(date -u +%Y%m%dT%H%M%SZ)-$RANDOM
mkdir -m 700 "$backup"
python3 "$release/deploy/production/cd-state.py" backup "$state/data/podetelar.db" "$backup/database.db"
cp -p "$state/release.env" "$backup/release.env"
cp -p "$state/livekit.yaml" "$backup/livekit.yaml"
printf '%s\n' "$old" > "$backup/current"
inode=$(stat -c '%d:%i' "$state/data/podetelar.db")
secrets=$(sha256sum "$state/.env" "$state/secrets.json" "$state/turn-secret")
publisher=$(sha256sum "$state/publisher/publisher.json")
sudo -n docker ps --format '{{.Names}} {{.ID}}' | grep -v '^podetelar-production-\(app\|livekit\)-1 ' | sort > "$backup/other-containers.before"
atomic_copy() { local temp; temp=$(mktemp "$2.XXXXXX"); cp -p "$1" "$temp"; mv -Tf "$temp" "$2"; }
activate_link() { local temp; temp=$root/current.cd-$RANDOM; ln -s "$1" "$temp"; mv -Tf "$temp" "$root/current"; }
rollback() {
  trap - ERR HUP TERM
  set +e
  failed=0
  if [[ $(readlink -f "$root/current") == "$release" && ! -f "$old/apps/server/src/voice-following.ts" ]]; then
    if ! compose stop app || ! python3 "$release/deploy/production/cd-state.py" revoke-discord-voice "$state/data/podetelar.db"; then
      echo "Could not safely roll back Discord voice access. Private recovery backup: $backup" >&2
      exit 1
    fi
  fi
  atomic_copy "$backup/release.env" "$state/release.env" || failed=1
  atomic_copy "$backup/livekit.yaml" "$state/livekit.yaml" || failed=1
  activate_link "$old" || failed=1
  # Restore code/config only. Never restore a DB over traffic written since backup.
  compose up -d --no-deps --wait --wait-timeout 90 livekit app || failed=1
  curl -fsS --max-time 10 -o /dev/null http://127.0.0.1:18080/api/health || failed=1
  if [[ $failed == 0 ]]; then
    echo 'Deployment failed; previous code/config restored. Live database retained.' >&2
  else
    echo "Deployment and rollback failed; private recovery backup: $backup" >&2
  fi
  exit 1
}
trap rollback ERR HUP TERM
# Preserve existing SFU settings/secrets; add only its private metrics listener.
if ! grep -q '^prometheus_port:' "$state/livekit.yaml"; then
  cp -p "$state/livekit.yaml" "$backup/livekit-next.yaml"
  printf '\nprometheus_port: 6789\n' >> "$backup/livekit-next.yaml"
  atomic_copy "$backup/livekit-next.yaml" "$state/livekit.yaml"
fi
grep -Eq '^prometheus_port: *6789 *$' "$state/livekit.yaml"
printf 'APP_IMAGE=%s\nLIVEKIT_USAGE_IMAGE=%s\n' "$app" "$sfu" > "$backup/release-next.env"
if [[ "$turn_mode" == set ]]; then
  printf 'CLOUDFLARE_TURN_KEY_ID=%s\nCLOUDFLARE_TURN_KEY_SECRET=%s\n' "$turn_id" "$turn_secret" >> "$backup/release-next.env"
fi
unset turn_secret turn_id
atomic_copy "$backup/release-next.env" "$state/release.env"
activate_link "$release"
compose up -d --no-deps --wait --wait-timeout 90 livekit app
compose exec -T app node --input-type=module - <<'JS'
import { RoomServiceClient } from 'livekit-server-sdk';
const client = new RoomServiceClient(process.env.LIVEKIT_INTERNAL_URL, process.env.LIVEKIT_API_KEY, process.env.LIVEKIT_API_SECRET);
let ready = false;
for (let attempt = 0; attempt < 15; attempt++) {
  try {
    await client.listRooms();
    const response = await fetch('http://livekit:6789/metrics', {signal: AbortSignal.timeout(3000)});
    const metrics = await response.text();
    ready = response.ok && /^podetelar_usage_enabled 1\s*$/m.test(metrics)
      && /^podetelar_screen_upload_quality_enabled 1\s*$/m.test(metrics);
    if (ready) break;
  } catch { /* Bounded first-start readiness, without logging media authority. */ }
  await new Promise(resolve => setTimeout(resolve, 2000));
}
if (!ready) throw new Error('SFU/usage collector readiness failed');
console.log('SFU API and private traffic collector ready');
JS
curl -fsS --retry 5 --retry-delay 2 --max-time 10 -o /dev/null http://127.0.0.1:18080/api/health
origin=$(sed -n 's/^PUBLIC_URL=//p' "$state/.env")
[[ "$origin" == https://* ]]
curl -fsS --retry 5 --retry-delay 2 --max-time 10 -o /dev/null "$origin/api/health"
[[ "$inode" == "$(stat -c '%d:%i' "$state/data/podetelar.db")" ]]
[[ "$secrets" == "$(sha256sum "$state/.env" "$state/secrets.json" "$state/turn-secret")" ]]
[[ "$publisher" == "$(sha256sum "$state/publisher/publisher.json")" ]]
python3 "$release/deploy/production/cd-state.py" verify "$backup/database.db" "$state/data/podetelar.db"
sudo -n docker ps --format '{{.Names}} {{.ID}}' | grep -v '^podetelar-production-\(app\|livekit\)-1 ' | sort > "$backup/other-containers.after"
cmp "$backup/other-containers.before" "$backup/other-containers.after"
[[ $(sudo -n docker inspect --format '{{.Config.Image}}' podetelar-production-app-1) == "$app" ]]
printf '%s\n' "$commit" > "$state/deployed-commit"
trap - ERR HUP TERM
printf 'Cloudflare TURN deployment mode applied: %s\n' "$turn_mode"
echo "Deployed $commit; existing database/traffic, credentials, portable download and unrelated services retained. Backup: $backup"
