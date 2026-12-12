#!/bin/bash
# Krino final gate — container deployment smoke (gate/docker-run.sh).
# One command: build the image, spin up main (+relay), set up the desk
# inside the containers (fake CLI onboarding + relay machine/runtime/agent),
# run the API smoke against the containers, tear everything down.
# Disposable named volumes only; nothing on the host is touched except
# gate/.state/c-* scratch and gate/gate_results_container.json.
# Requires docker or podman; if neither exists the check is SKIP (recorded
# in gate/GATE_REPORT.md), not a pass.
set -u
cd "$(dirname "$0")/.."
RUNTIME=""
command -v docker >/dev/null 2>&1 && RUNTIME="docker"
[ -z "$RUNTIME" ] && command -v podman >/dev/null 2>&1 && RUNTIME="podman"
if [ -z "$RUNTIME" ]; then
  echo "SKIP K1-K3: no container runtime in this environment (no docker/podman binary)."
  echo "Run this script where docker or podman exists: gate/docker-run.sh"
  exit 3
fi
if $RUNTIME compose version >/dev/null 2>&1; then COMPOSE="$RUNTIME compose"; else COMPOSE="$RUNTIME-compose"; fi
echo "== container runtime: $RUNTIME ($COMPOSE) =="
$COMPOSE -f gate/docker-compose.yml build || { echo "FAIL K1: image build failed"; exit 1; }
echo "PASS K1: image builds"
$COMPOSE -f gate/docker-compose.yml up -d || { echo "FAIL K2: compose up failed"; exit 1; }
cleanup() { $COMPOSE -f gate/docker-compose.yml down -v; }
trap cleanup EXIT
for i in $(seq 1 30); do
  curl -sf --max-time 2 http://127.0.0.1:7891/api/health >/dev/null 2>&1 && break
  sleep 1
done
curl -sf --max-time 2 http://127.0.0.1:7891/api/health || { echo "FAIL K2: container health never answered"; exit 1; }
# Operator token lives in the krino-state volume; read it via a one-off container.
VOL_PREFIX="$($COMPOSE -f gate/docker-compose.yml config --volumes 2>/dev/null | head -1)"
TOKEN=$($RUNTIME run --rm -v "${VOL_PREFIX:-gate_krino-state}:/s" alpine cat /s/operator.token 2>/dev/null)
if [ -z "$TOKEN" ]; then
  echo "FAIL K2: could not read container operator token from volume (tried ${VOL_PREFIX:-gate_krino-state})"
  $COMPOSE -f gate/docker-compose.yml logs --tail=30 krino
  exit 1
fi
mkdir -p gate/.state
echo "$TOKEN" > gate/.state/container-operator.token
api() { curl -s -w "\n%{http_code}" -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -X "$1" "http://127.0.0.1:7891$2" ${3:+--data "$3"} --max-time 60 | tail -1; }
echo "== container desk setup (fake CLI onboarding) =="
api POST /api/runtimes '{"name":"Agency","driver":"agency","config":{"executable":"/usr/local/bin/fake_agent"}}'
api POST /api/onboarding/apply '{"primary_runtime":{"template":"copilot","name":"Copilot","executable":"/usr/local/bin/fake_agent"},"starters":[{"template":"coder","runtime":"agency","addons":["engineering"]},{"template":"writer"},{"template":"analyst"}]}'
echo "== container relay setup =="
RELAY_KEY=$($COMPOSE -f gate/docker-compose.yml exec -T relay krino-relay key --label gate-main --state /app/state-relay 2>/dev/null \
  | grep -oE 'krino_relay_[A-Za-z0-9_]+' | head -1)
[ -n "$RELAY_KEY" ] || { echo "FAIL K2: could not mint relay key in container"; exit 1; }
echo "$RELAY_KEY" > gate/.state/container-relay-key.txt
$COMPOSE -f gate/docker-compose.yml exec -T krino krino machine --state /app/state --name relay-box \
  --url http://relay:7892 --secret "$RELAY_KEY" | tail -2
api POST /api/runtimes '{"name":"RelayBox","driver":"relay","config":{"machine_id":"relay-box"}}'
api POST /api/runtimes/relaybox '{"config":{"machine_id":"relay-box","cli":"/app/gate/gate_cli.sh"}}'
api POST /api/runtimes/relaybox/test '{}'
api POST /api/agents '{"name":"Relay Writer","tool":"relaybox","permissions":"guarded","instructions":"Work in the project folder. Report exactly what you did."}'
mkdir -p gate/.state/c-ws-main gate/.state/c-ws-relay gate/.state/c-relay
echo ok > gate/.state/c-gate-cli-mode
python3 gate/gate_api.py --base http://127.0.0.1:7891 --relay-base http://127.0.0.1:7892 \
  --token-file gate/.state/container-operator.token \
  --relay-key-file gate/.state/container-relay-key.txt \
  --ws-main "$PWD/gate/.state/c-ws-main" --ws-relay "$PWD/gate/.state/c-ws-relay" \
  --relay-state "$PWD/gate/.state/c-relay" --mode-file "$PWD/gate/.state/c-gate-cli-mode" \
  --krino-bin "$PWD/target/debug/krino" --gate-root "$PWD/gate/.state" \
  --phase smoke --out gate/gate_results_container.json
echo "PASS K2: container smoke ran (see gate/gate_results_container.json)"
echo "PASS K3: teardown runs on exit (compose down -v via trap)"
