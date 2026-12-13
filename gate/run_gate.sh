#!/bin/bash
# Krino final gate — HEAVY CHECKPOINT runner (one heavy run per checkpoint).
#
# Loop order (Abdul, 2026-12-10): iterate the FAST deterministic inner loop
# (gate/run_deterministic.sh) until green; then run ONE heavy checkpoint
# (this script, --heavy); record failures as it goes; re-address failures
# with localized deterministic tests; get the inner loop green again; only
# then run the heavy checkpoint again. Never loop the heavy test for
# intermediary results.
#
# Modes:
#   gate/run_gate.sh --deterministic       fast inner loop only
#   gate/run_gate.sh --full-deterministic  full cargo test + m4 and m5 journeys
#   gate/run_gate.sh --heavy               ONE heavy run: build, disposable
#                                          main+relay, API smoke+battle+stress
#   gate/run_gate.sh --full                full-deterministic, then --heavy
#   gate/run_gate.sh --container           container deployment smoke (needs docker/podman)
#
# Heavy run: disposable state under gate/.state/ (git-ignored), main on
# 127.0.0.1:7891, relay on 127.0.0.1:7892, IPv6 probe on [::1]:7893.
# No real LLM calls (fake_agent CLI + gate/gate_cli.sh). Never touches
# ~/workspace/krino-live-test state or any live desk.
set -u
set -o pipefail
cd "$(dirname "$0")/.." || exit 1
umask 077
export PATH="$HOME/.cargo/bin:$PATH"
MODE="${1:---heavy}"
ROOT="$(pwd)/gate/.state"
MAIN_PORT=7891; RELAY_PORT=7892
KRINO="target/debug/krino"; RELAY="target/debug/krino-relay"; FAKE="target/debug/examples/fake_agent"

case "$MODE" in
  --deterministic) exec gate/run_deterministic.sh ;;
  --container)     exec gate/docker-run.sh ;;
  --full-deterministic)
    mkdir -p "$ROOT" || exit 1
    echo "== full deterministic: cargo test --locked =="
    cargo test --locked > gate/.state/full-cargo-test.log 2>&1
    status=$?
    echo "cargo test exit=$status (log gate/.state/full-cargo-test.log)"
    grep -E "test result:" gate/.state/full-cargo-test.log | tail -5
    [ "$status" -eq 0 ] || exit "$status"
    echo "== m4 and m5 journeys =="
    cargo build --locked --bin krino --example fake_agent || exit $?
    exec python3 tests/journeys.py --krino "$KRINO" --fake "$FAKE" \
      --only m4_approval_dir_and_expiry,m5_script_lifecycle ;;
esac
[ "$MODE" = "--heavy" ] || [ "$MODE" = "--full" ] || { echo "unknown mode $MODE"; exit 2; }

# An aborted build or preflight must not leave an old green report at the
# path consumed by callers. Keep the earlier evidence under the state dir.
set -e
mkdir -p "$ROOT"
if [ -f gate/gate_results.json ]; then
  previous=$(mktemp "$ROOT/previous-results.XXXXXXXX")
  mv gate/gate_results.json "$previous"
  echo "Previous results preserved at $previous"
fi

if [ "$MODE" = "--full" ]; then
  "$0" --full-deterministic || { echo "FULL DETERMINISTIC NOT GREEN — heavy checkpoint refused."; exit 1; }
fi

# ---- build (only what the heavy run needs) ----
cargo build --locked --bin krino --bin krino-relay --example fake_agent 2>&1 | tail -2
chmod +x gate/gate_cli.sh gate/gate_api.py

# ---- disposable state ----
# Remove ONLY disposable state, never prior gate evidence. Git creates
# repo-smoke.worktrees next to the repository. Leaving those checkouts
# behind consumes both worktree names on successive S14 runs.
# full-cargo-test.log / deterministic.log / coverage output live under
# gate/.state/ too and must survive a heavy run (gate run 1 wiped them).
for d in main relay home-main home-relay ws-main ws-relay logs ipv6 tls home-tls repo-smoke repo-smoke.worktrees fake-home; do
  rm -rf "$ROOT/$d"
done
mkdir -p "$ROOT/main" "$ROOT/relay" "$ROOT/home-main" "$ROOT/home-relay" \
         "$ROOT/ws-main" "$ROOT/ws-relay" "$ROOT/logs"
echo ok > "$ROOT/gate-cli-mode"
export GATE_CLI_MODE_FILE="$ROOT/gate-cli-mode"
export KRINO_FAKE_HOME="$ROOT/fake-home"

cleanup() {
  echo "== stopping gate servers =="
  # Only touch servers started by this invocation, including on setup failure.
  for pid in "$MAIN_PID" "$RELAY_PID" "$TLS_PID"; do
    [ -n "$pid" ] || continue
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  done
  curl -s --max-time 2 "http://127.0.0.1:$MAIN_PORT/api/health" >/dev/null 2>&1 \
    && echo "WARN: main still answering on $MAIN_PORT" || echo "main down"
  curl -s --max-time 2 "http://127.0.0.1:$RELAY_PORT/relay/v1/health" >/dev/null 2>&1 \
    && echo "WARN: relay still answering on $RELAY_PORT" || echo "relay down"
}
MAIN_PID=""; RELAY_PID=""; TLS_PID=""; TLS_BASE=""
trap cleanup EXIT

# ---- relay first (main needs its key) ----
HOME="$ROOT/home-relay" "$RELAY" serve --state "$ROOT/relay" --port "$RELAY_PORT" \
  > "$ROOT/logs/relay.log" 2>&1 &
RELAY_PID=$!
for i in $(seq 1 30); do
  curl -s --max-time 2 "http://127.0.0.1:$RELAY_PORT/relay/v1/health" >/dev/null 2>&1 && break
  sleep 1
done
RELAY_KEY=$(HOME="$ROOT/home-relay" "$RELAY" key --label gate-main --state "$ROOT/relay" 2>/dev/null \
  | grep -E '^krino_relay_[A-Za-z0-9_-]+$')
[ -n "$RELAY_KEY" ] || { echo "FATAL: could not mint relay key"; exit 1; }
echo "$RELAY_KEY" > "$ROOT/relay-key.txt"
echo "relay up pid=$RELAY_PID key minted"

# ---- main ----
HOME="$ROOT/home-main" USERPROFILE="$ROOT/home-main" \
  "$KRINO" serve --state "$ROOT/main" --port "$MAIN_PORT" \
  --copilot "$FAKE" --agency "$FAKE" --max-agents 3 \
  > "$ROOT/logs/main.log" 2>&1 &
MAIN_PID=$!
for i in $(seq 1 30); do
  [ -f "$ROOT/main/operator.token" ] && curl -s --max-time 2 "http://127.0.0.1:$MAIN_PORT/api/health" >/dev/null 2>&1 && break
  sleep 1
done
TOKEN=$(cat "$ROOT/main/operator.token")
[ -n "$TOKEN" ] || { echo "FATAL: no operator token"; exit 1; }
echo "main up pid=$MAIN_PID"

# ---- TLS positive probe server (S17b) ----
if "$KRINO" serve --help 2>&1 | grep -q -- "--tls"; then
  echo "== binary offers --tls: starting TLS probe server on 7894 =="
  mkdir -p "$ROOT/tls" "$ROOT/home-tls"
  HOME="$ROOT/home-tls" USERPROFILE="$ROOT/home-tls" \
    "$KRINO" serve --state "$ROOT/tls" --port 7894 --tls \
    --copilot "$FAKE" --agency "$FAKE" --max-agents 1 \
    > "$ROOT/logs/tls.log" 2>&1 &
  TLS_PID=$!
  for i in $(seq 1 30); do
    curl -sk --max-time 2 "https://127.0.0.1:7894/api/health" >/dev/null 2>&1 && break
    sleep 1
  done
  if curl -sk --max-time 2 "https://127.0.0.1:7894/api/health" | grep -q '"ok":true'; then
    TLS_BASE="https://127.0.0.1:7894"; echo "TLS probe server up pid=$TLS_PID"
  else
    echo "WARN: --tls server did not answer https health (see $ROOT/logs/tls.log); S17b will fail, not skip"
    TLS_BASE="https://127.0.0.1:7894"
  fi
else
  echo "FATAL: the TLS checkpoint requires a binary with --tls"
  exit 1
fi

api() { # method path [json]
  curl -fsS -w "\n%{http_code}" -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
    -X "$1" "http://127.0.0.1:$MAIN_PORT$2" ${3:+--data "$3"} --max-time 60
}
echo "== onboarding (fake CLIs as Copilot/Agency) =="
api POST /api/runtimes '{"name":"Agency","driver":"agency","config":{"executable":"'"$PWD/$FAKE"'"}}' | tail -1
api POST /api/onboarding/apply '{"primary_runtime":{"template":"copilot","name":"Copilot","executable":"'"$PWD/$FAKE"'"},"starters":[{"template":"coder","runtime":"agency","addons":["engineering"]},{"template":"writer"},{"template":"analyst"}]}' | tail -1

echo "== relay machine + runtime + agent =="
HOME="$ROOT/home-main" "$KRINO" machine --state "$ROOT/main" --name relay-box \
  --url "http://127.0.0.1:$RELAY_PORT" --secret "$RELAY_KEY" | tail -2
api POST /api/runtimes '{"name":"RelayBox","driver":"relay","config":{"machine_id":"relay-box"}}' | tail -1
api POST /api/runtimes/relaybox '{"config":{"machine_id":"relay-box","cli":"'"$PWD/gate/gate_cli.sh"'"}}' | tail -1
api POST /api/runtimes/relaybox/test '{}' | tail -1
api POST /api/agents '{"name":"Relay Writer","tool":"relaybox","permissions":"guarded","instructions":"Work in the project folder. Report exactly what you did."}' | tail -1

# ---- heavy checkpoint: ONE run of smoke+battle+stress ----
echo "== heavy checkpoint: gate_api.py (smoke+battle+stress, once) =="
python3 gate/gate_api.py --base "http://127.0.0.1:$MAIN_PORT" \
  --relay-base "http://127.0.0.1:$RELAY_PORT" \
  --token-file "$ROOT/main/operator.token" --relay-key-file "$ROOT/relay-key.txt" \
  --ws-main "$ROOT/ws-main" --ws-relay "$ROOT/ws-relay" \
  --relay-state "$ROOT/relay" --mode-file "$ROOT/gate-cli-mode" \
  --krino-bin "$PWD/$KRINO" --gate-root "$ROOT" \
  --tls-base "$TLS_BASE" \
  --phase all --out gate/gate_results.json
echo "== heavy checkpoint done; results: gate/gate_results.json =="
python3 -c "
import json
r=json.load(open('gate/gate_results.json'))
from collections import Counter
print(Counter((v['phase'],v['status']) for v in r.values()))
print('FAIL/SKIP:')
for v in r.values():
    if v['status']!='pass': print(' ',v['id'],v['status'],'('+v['expected']+')',v['detail'][:160])
"
