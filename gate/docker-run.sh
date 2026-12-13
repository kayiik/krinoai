#!/usr/bin/env bash
# Build and smoke-test a unique, disposable project. Never reuse a desk or
# publish its ports. Keep only the results file, even when a check fails.
set -euo pipefail
cd "$(dirname "$0")/.."
out=gate/gate_results_container.json
rm -f "$out"
if command -v docker >/dev/null && docker compose version >/dev/null 2>&1; then
  compose=(docker compose)
elif command -v docker >/dev/null && command -v docker-compose >/dev/null; then
  compose=(docker-compose)
elif command -v podman >/dev/null && podman compose version >/dev/null 2>&1; then
  compose=(podman compose)
elif command -v podman >/dev/null && command -v podman-compose >/dev/null; then
  compose=(podman-compose)
else
  echo "SKIP K1-K3: Docker or Podman with Compose is required."
  exit 3
fi
project="krino-gate-$$-$RANDOM"
compose+=(-p "$project" -f gate/docker-compose.yml)
cleanup() {
  local rc=$?
  trap - EXIT
  if "${compose[@]}" down -v --rmi local; then
    echo "PASS K3: removed the disposable project and volumes"
  else
    echo "FAIL K3: cleanup failed for $project" >&2
    rc=1
  fi
  exit "$rc"
}
trap cleanup EXIT
"${compose[@]}" build
echo "PASS K1: built the gate images"
"${compose[@]}" up -d --no-build
rc=0
"${compose[@]}" exec -T krino gate/container-smoke.sh || rc=$?
"${compose[@]}" exec -T krino cat /app/gate/.state/results.json > "$out.tmp" || {
  rm -f "$out.tmp"
  echo "FAIL K2: missing smoke results" >&2
  exit 1
}
if [[ ! -s "$out.tmp" ]]; then
  rm -f "$out.tmp"
  echo "FAIL K2: empty smoke results" >&2
  exit 1
fi
mv "$out.tmp" "$out"
if (( rc != 0 )); then
  echo "FAIL K2: container smoke failed, see $out" >&2
  exit "$rc"
fi
echo "PASS K2: container smoke passed, see $out"
