#!/usr/bin/env bash
# Runs in the krino container. Both services see the same absolute paths
# for workspaces, the test repository and files created by the mock relay.
set -euo pipefail
umask 077
cd "$(dirname "$0")/.."
root="$PWD/gate/.state"
base=http://127.0.0.1:7891
relay=http://127.0.0.1:7892
tls=https://127.0.0.1:7894
fake=$(command -v fake_agent)
mkdir -p "$root/ws-main" "$root/ws-relay"
echo ok > "$root/gate-cli-mode"

wait_http() {
  local url=$1 expected=$2 code
  for _ in {1..30}; do
    # Only the disposable, self-signed local TLS server uses HTTPS.
    code=$(curl -ksS --max-time 2 -o /dev/null -w '%{http_code}' "$url" 2>/dev/null || true)
    if [[ $code == "$expected" ]]; then return 0; fi
    sleep 1
  done
  echo "No HTTP $expected from $url" >&2
  return 1
}
wait_http "$base/api/health" 200
wait_http "$relay/relay/v1/health" 401
krino serve --state "$root/tls" --port 7894 --tls \
  --copilot "$fake" --agency "$fake" --max-agents 1 >"$root/tls.log" 2>&1 &
tls_pid=$!
trap 'kill "$tls_pid" 2>/dev/null || true; wait "$tls_pid" 2>/dev/null || true' EXIT
wait_http "$tls/api/health" 200

token=$(<state/operator.token)
[[ -n $token ]]
post() {
  curl -fsS --max-time 60 -H "Authorization: Bearer $token" \
    -H 'Content-Type: application/json' --data "$2" -o /dev/null "$base$1"
}
post /api/runtimes '{"name":"Agency","driver":"agency","config":{"executable":"'"$fake"'"}}'
post /api/onboarding/apply '{"primary_runtime":{"template":"copilot","name":"Copilot","executable":"'"$fake"'"},"starters":[{"template":"coder","runtime":"agency","addons":["engineering"]},{"template":"writer"},{"template":"analyst"}]}'
krino-relay key --label gate-main --state "$root/relay" \
  | grep -E '^krino_relay_[A-Za-z0-9_-]+$' > "$root/relay-key.txt"
krino machine --state "$PWD/state" --name relay-box \
  --url "$relay" --secret "$(<"$root/relay-key.txt")" >/dev/null
post /api/runtimes '{"name":"RelayBox","driver":"relay","config":{"machine_id":"relay-box"}}'
post /api/runtimes/relaybox '{"config":{"machine_id":"relay-box","cli":"'"$PWD"'/gate/gate_cli.sh"}}'
post /api/runtimes/relaybox/test '{}'
post /api/agents '{"name":"Relay Writer","tool":"relaybox","permissions":"guarded","instructions":"Work in the project folder. Report exactly what you did."}'

python3 gate/gate_api.py --base "$base" --relay-base "$relay" --tls-base "$tls" \
  --token-file "$PWD/state/operator.token" --relay-key-file "$root/relay-key.txt" \
  --ws-main "$root/ws-main" --ws-relay "$root/ws-relay" --relay-state "$root/relay" \
  --mode-file "$root/gate-cli-mode" --krino-bin "$(command -v krino)" --gate-root "$root" \
  --phase smoke --out "$root/results.json"
