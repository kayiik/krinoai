#!/bin/bash
# Deterministic mock relay CLI for the Krino final gate (gate/gate_cli.sh).
# v1 relay protocol: the first line on stdin is the prompt; the process may
# keep stdin open for steering afterwards. This CLI reads ONLY line 1, like a
# minimal CLI would, so it doubles as the N3 probe: if the first line is the
# profile header instead of the brief, the brief-named file is never created.
#
# Modes, in priority order: GATE_CLI_MODE env; the file named by
# GATE_CLI_MODE_FILE; <script-dir>/.state/gate-cli-mode (works even if the
# relay scrubs env — the script knows where it lives); else ok.
# The gate writes the mode into <repo>/gate/.state/gate-cli-mode before each
# relay mission — relay missions in this gate run sequentially, so there is
# no race. Default: ok.
_SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
_MODE_FILE="${GATE_CLI_MODE_FILE:-$_SCRIPT_DIR/.state/gate-cli-mode}"
if [ -n "${GATE_CLI_MODE:-}" ]; then
  mode="$GATE_CLI_MODE"
elif [ -f "$_MODE_FILE" ]; then
  mode="$(cat "$_MODE_FILE" 2>/dev/null)"
else
  mode="ok"
fi
mode="$(printf '%s' "$mode" | tr -d '[:space:]')"
[ -z "$mode" ] && mode=ok
#   ok     - create the first *.txt named in line 1 (default relay-hello.txt), print DONE, exit 0
#   nofile - reply DONE but create nothing (N2 probe: claimed deliverable never verified)
#   hang   - create nothing, sleep 600s (N1/T2/T3 probe: abandoned relay child)
# Logs the first line to stderr so the gate can assert what the relay sent.
IFS= read -r line || line=""
echo "gate-cli saw prompt first line: ${line:0:200}" >&2
echo "gate-cli mode=${mode} (mode_file=${_MODE_FILE}) pid=$$" >&2
if [ "$mode" = "hang" ]; then
  echo "gate-cli: hanging (mode=hang) pid=$$" >&2
  sleep 600
  exit 0
fi
if [ "$mode" = "nofile" ]; then
  echo "DONE: (nofile mode) claimed the work without creating any file. Prompt first line was: ${line:0:200}"
  exit 0
fi
file=$(printf '%s' "$line" | grep -oE '[A-Za-z0-9_.-]+\.txt' | head -1)
file=${file:-relay-hello.txt}
echo "hello from gate relay host" > "$file"
echo "DONE: created $file in $(pwd). Prompt first line was: ${line:0:200}"
exit 0
