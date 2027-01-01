#!/usr/bin/env bash
# Deploy the currently checked-out commit on THIS host. See DEPLOY_RUNBOOK.md.
#
#   ops/deploy.sh dashboard   rebuild the static dashboard; no node restart
#   ops/deploy.sh node        replace the bootnode or validator container
#
# `node` reuses whatever compose project and files the running container was
# started with, touches only that one service, and puts the old image and the
# old chain state back if the new node does not serve the same chain.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
die() { echo "❌ $*" >&2; exit 1; }
[ -z "$(git status --porcelain --untracked-files=no)" ] || die "uncommitted changes here; commit or stash them first"
COMMIT="$(git rev-parse HEAD)"

dashboard() {
  rm -rf dashboard/dist-new
  docker run --rm -u "$(id -u):$(id -g)" -e HOME=/tmp -e VITE_API_BASE="${VITE_API_BASE:-https://node.hikmalayer.com}" \
    -v "$PWD/dashboard:/app" -w /app "${NODE_IMAGE:-node:22}" sh -c 'npm ci && npx vite build --outDir dist-new'
  grep -rq hikmalayer-hybrid-kdf-v2 dashboard/dist-new/assets || die "built bundle lacks the fixed key derivation"
  ! grep -rq hikmalayer-pq-key-v1 dashboard/dist-new/assets || die "built bundle still has the vulnerable derivation"
  # Copy into dist/, never replace it: Caddy bind-mounts that directory.
  mkdir -p dashboard/dist
  rm -rf dashboard/dist.bak && cp -r dashboard/dist dashboard/dist.bak
  cp -r dashboard/dist-new/. dashboard/dist/
  # Stop serving superseded bundles, or a cached page keeps loading them.
  local f; for f in dashboard/dist/assets/*; do [ -e "dashboard/dist-new/assets/${f##*/}" ] || rm -rf "$f"; done
  rm -rf dashboard/dist-new
  # Caddy reads its config through a file mount, which only a restart re-opens.
  if docker ps --format '{{.Names}}' | grep -qx hikmalayer-caddy &&
    ! docker exec hikmalayer-caddy cat /etc/caddy/Caddyfile | cmp -s - ops/caddy/Caddyfile.mainnet; then
    docker run --rm -v "$PWD/ops/caddy/Caddyfile.mainnet:/c:ro" "$(docker inspect -f '{{.Image}}' hikmalayer-caddy)" \
      caddy validate --adapter caddyfile --config /c >/dev/null 2>&1 || die "new Caddyfile is invalid; dashboard updated, Caddy left as it was"
    docker restart hikmalayer-caddy >/dev/null
  fi
  echo "✅ dashboard rebuilt from $COMMIT (previous version in dashboard/dist.bak)"
}

node() {
  local c; c="$(docker ps --format '{{.Names}}' | grep -xE 'hikmalayer-(bootnode|validator)')" || die "no running bootnode or validator container on this host"
  # The miner paces HKM emission: bootnode only, 117s. See systemd/README.md.
  local miner="${MINER_SCRIPT:-/usr/local/bin/hikmalayer-miner.sh}"
  if [ -f "$miner" ]; then
    [ "$c" = hikmalayer-bootnode ] || die "$miner is installed on a validator; remove it, it would accelerate emission"
    grep -qx 'BLOCK_SECONDS=117' "$miner" || die "$miner does not use BLOCK_SECONDS=117; that changes the emission schedule"
  fi

  label() { docker inspect -f "{{index .Config.Labels \"com.docker.compose.$1\"}}" "$c"; }
  local svc dir files=() f backup image state
  svc="$(label service)"; dir="$(label project.working_dir)"
  while read -r f; do files+=(-f "$f"); done < <(label project.config_files | tr , '\n')
  local compose=(docker compose -p "$(label project)" --project-directory "$dir" "${files[@]}")
  stats() { docker exec "$c" curl -sf "localhost:3000/$1" 2>/dev/null || true; }
  blocks() { stats blockchain/stats | grep -o '"total_blocks":[0-9]*' | cut -d: -f2; }
  state="$(docker inspect -f '{{range .Config.Env}}{{println .}}{{end}}' "$c" | sed -n 's/^HIKMALAYER_STATE_PATH=//p')"
  state="${state:-/app/data/state.json}"
  image="$("${compose[@]}" config --images "$svc" | head -1)"
  backup="$HOME/hikmalayer-backup-$(date +%Y%m%d-%H%M%S)"; mkdir -p "$backup"

  echo "→ building $COMMIT (the current node keeps running)"
  docker tag "$(docker inspect -f '{{.Image}}' "$c")" hikmalayer-rollback:latest
  "${compose[@]}" build --build-arg HIKMALAYER_BUILD_COMMIT="$COMMIT" "$svc"

  echo "→ replaying a copy of this host's chain with the new build"
  docker cp "$c:$state" "$backup/state.json"
  docker run --rm --network none -v "$backup:/b:ro" -e REAL_STATE=/b/state.json "$image" ops/scripts/preflight-check.sh \
    || die "pre-flight failed; nothing was changed"

  local before; before="$(blocks)"
  echo "→ switching at block $before"
  docker stop "$c" >/dev/null
  docker cp "$c:$state" "$backup/state.json"
  # A validator whose chain lived inside its container would lose it here.
  [ -e "$dir/data/state.json" ] || { mkdir -p "$dir/data" && cp "$backup/state.json" "$dir/data/"; }
  "${compose[@]}" up -d --no-deps "$svc" || true

  for _ in $(seq "${VERIFY_TIMEOUT:-300}"); do
    if stats version | grep -q "\"$COMMIT\"" && [ "$(blocks)" -ge "$before" ]; then
      echo "✅ $c serves commit $COMMIT at block $(blocks) (backup: $backup)"; return
    fi
    sleep 1
  done
  echo "→ new node did not come up on the same chain; rolling back" >&2
  docker logs --tail 15 "$c" >&2 || true
  docker tag hikmalayer-rollback:latest "$image"
  "${compose[@]}" up -d --no-deps --force-recreate --no-start "$svc"
  docker cp "$backup/state.json" "$c:$state"
  docker start "$c" >/dev/null
  die "rolled back to the previous image and chain state (backup: $backup)"
}

case "${1:-}" in dashboard | node) "$1" ;; *) die "usage: ops/deploy.sh dashboard|node" ;; esac
