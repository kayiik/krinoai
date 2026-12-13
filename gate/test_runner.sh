#!/bin/bash
# Prove the deterministic checkpoint fails closed without starting any servers.
set -eu
cd "$(dirname "$0")/.."
mkdir -p target
root=$(mktemp -d "$PWD/target/gate-runner.XXXXXXXX")
trap 'rm -rf "$root"' EXIT
mkdir -p "$root/gate" "$root/tests" "$root/.cargo/bin"
cp gate/run_gate.sh gate/run_deterministic.sh "$root/gate/"
cd "$root"
export HOME="$root"
cat > .cargo/bin/cargo <<'EOF'
#!/bin/bash
echo "$1" >> calls
if [ "$1" = test ]; then exit "$TEST_STATUS"; fi
if [ "$1" = build ]; then exit "$BUILD_STATUS"; fi
exit 99
EOF
chmod +x .cargo/bin/cargo
cat > tests/journeys.py <<'EOF'
import os, pathlib, sys
args = sys.argv[1:]
assert set(args[args.index("--only") + 1].split(",")) == {
    "m4_approval_dir_and_expiry", "m5_script_lifecycle"}
with pathlib.Path("calls").open("a") as out:
    out.write("journeys\n")
sys.exit(int(os.environ["JOURNEY_STATUS"]))
EOF

check() {
  : > calls
  status=0
  TEST_STATUS="$1" BUILD_STATUS="$2" JOURNEY_STATUS="$3" \
    gate/run_gate.sh --full-deterministic > log 2>&1 || status=$?
  if [ "$status" != "$4" ] || [ "$(paste -sd, calls)" != "$5" ]; then
    cat log >&2
    echo "Expected exit $4 and $5, got $status and $(paste -sd, calls)" >&2
    exit 1
  fi
}
check 0 0 0 0 test,build,journeys
check 3 0 0 3 test
check 0 4 0 4 test,build
check 0 0 5 5 test,build,journeys
echo '{"old":{"status":"pass"}}' > gate/gate_results.json
if TEST_STATUS=3 BUILD_STATUS=0 JOURNEY_STATUS=0 gate/run_gate.sh --full >log 2>&1; then
  echo "A failed preflight permitted a heavy run" >&2
  exit 1
fi
grep -q 'heavy checkpoint refused' log
test ! -e gate/gate_results.json
grep -q '"old"' gate/.state/previous-results.*

# A renamed or ignored filter must fail even when other filters in its
# group match. Real Cargo returns zero for both of these cases.
cat > .cargo/bin/cargo <<'EOF'
#!/bin/bash
if [ "${!#}" = relay::client ]; then
  echo "test result: ok. 0 passed; 0 failed; $IGNORED ignored"
else
  echo "test result: ok. 1 passed; 0 failed; 0 ignored"
fi
EOF
for ignored in 0 1; do
  if IGNORED="$ignored" gate/run_gate.sh --deterministic > log 2>&1; then
    echo "Gate accepted an empty relay::client filter" >&2
    exit 1
  fi
  grep -q 'FAIL U-A1' log
  grep -q 'No test ran for relay::client' log
done
echo "Gate runner status checks passed."
