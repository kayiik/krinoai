#!/bin/bash
# Krino final gate — HONEST coverage measurement (gate/coverage.sh).
# Preferred method (works in this VM): rustc's built-in coverage via the
# llvm-tools component — no cargo-llvm-cov / tarpaulin install needed:
#   gate/coverage.sh --llvm
# That runs the full suite instrumented (several minutes), merges the
# profiles, and prints the llvm-cov summary. It never invents a
# percentage and never chases 100%.
# Usage: gate/coverage.sh [--llvm]  (no flag = report what is already measured)
set -u
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"
OUT="gate/coverage_report.txt"
mkdir -p gate/.state
if [ "${1:-}" = "--llvm" ]; then
  rustup component add llvm-tools-preview 2>&1 | tail -1
  LLVM_BIN="$HOME/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/lib/rustlib/x86_64-unknown-linux-gnu/bin"
  rm -rf gate/.state/cov gate/.state/cov-good gate/.state/cov.profdata
  mkdir -p gate/.state/cov
  LLVM_PROFILE_FILE="$PWD/gate/.state/cov/%p-%m.profraw" RUSTFLAGS="-C instrument-coverage" \
    cargo test --locked > gate/.state/cov-test.log 2>&1
  echo "instrumented test exit=$? (log gate/.state/cov-test.log)"
  grep -E "test result" gate/.state/cov-test.log
  mkdir -p gate/.state/cov-good
  for f in gate/.state/cov/*.profraw; do
    "$LLVM_BIN/llvm-profdata" merge -sparse "$f" -o /dev/null 2>/dev/null \
      && cp "$f" gate/.state/cov-good/ || echo "excluded corrupt profile: $f"
  done
  "$LLVM_BIN/llvm-profdata" merge -sparse gate/.state/cov-good/*.profraw \
    -o gate/.state/cov.profdata
  BINS=$(ls target/debug/build/krino/*/out/krino-* target/debug/build/krino/*/out/krino_relay-* 2>/dev/null | grep -v '\.d$')
  {
    echo "Krino coverage — llvm-cov (instrumented full suite)"
    echo "date: $(date -u +%FT%TZ)  branch: $(git branch --show-current)  HEAD: $(git rev-parse --short HEAD)"
    echo "note: corrupt .profraw files (if any) were excluded above; counts include #[cfg(test)] code."
    "$LLVM_BIN/llvm-cov" report --instr-profile=gate/.state/cov.profdata \
      $(for b in $BINS; do echo "--object $b"; done) \
      --ignore-filename-regex='/\.cargo/registry|/rustc/' | tee gate/.state/coverage-llvm.txt | tail -3
  } | tee "$OUT"
  exit 0
fi
{
echo "Krino coverage — honest measurement"
echo "date: $(date -u +%FT%TZ)  branch: $(git branch --show-current)  HEAD: $(git rev-parse --short HEAD)"
echo
if [ -f gate/.state/coverage-llvm.txt ]; then
  echo "Measured already (llvm-cov, instrumented full suite):"
  grep -E "TOTAL" gate/.state/coverage-llvm.txt | tail -1
  echo "Full per-file report: gate/.state/coverage-llvm.txt (re-run with --llvm to refresh)"
elif command -v cargo-llvm-cov >/dev/null 2>&1; then
  echo "tool: cargo-llvm-cov (already installed)"
  cargo llvm-cov --locked --summary-only 2>&1 | tail -30
elif command -v cargo-tarpaulin >/dev/null 2>&1; then
  echo "tool: cargo-tarpaulin (already installed)"
  cargo tarpaulin --locked --out Stdout 2>&1 | tail -20
else
  echo "tool: NONE available (no cargo-llvm-cov, no cargo-tarpaulin installed; llvm-tools component installed: $(rustup component list --installed 2>/dev/null | grep -c llvm-tools || true))"
  echo "RESULT: real line coverage has NOT been measured yet."
  echo "Run gate/coverage.sh --llvm for the instrumented measurement (llvm-tools component, no tool compile needed),"
  echo "or install cargo-llvm-cov / tarpaulin. What CAN be measured without a tool:"
  echo
  echo "--- cargo test counts (full suite; see gate/.state/full-cargo-test.log) ---"
  grep -E "test result:" gate/.state/full-cargo-test.log 2>/dev/null | tail -5 \
    || echo "(full cargo test log not present — run gate/run_gate.sh --full-deterministic first)"
  echo
  echo "--- source size (what the tests cover) ---"
  echo "Rust source lines (src/): $(find src -name '*.rs' | xargs wc -l | tail -1)"
  echo "Rust test functions (#[test] in src/): $(grep -rn '#\[test\]' src --include=*.rs | wc -l)"
  echo "Test binaries: krino, krino-relay (see full cargo test log for per-binary counts)"
fi
} | tee "$OUT"
