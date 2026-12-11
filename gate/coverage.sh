#!/bin/bash
# Krino final gate — HONEST coverage measurement (gate/coverage.sh).
# Tries, in order: cargo-llvm-cov, cargo-tarpaulin. If neither can run in
# this VM, it says so plainly and falls back to what CAN be measured:
# full cargo test counts per binary + source line counts. It never invents
# a percentage and never chases 100%.
# Usage: gate/coverage.sh [--install]  (--install allows cargo install of the tool)
set -u
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"
OUT="gate/coverage_report.txt"
mkdir -p gate/.state
{
echo "Krino coverage — honest measurement"
echo "date: $(date -u +%FT%TZ)  branch: $(git branch --show-current)  HEAD: $(git rev-parse --short HEAD)"
echo
if command -v cargo-llvm-cov >/dev/null 2>&1; then
  echo "tool: cargo-llvm-cov (already installed)"
  cargo llvm-cov --locked --summary-only 2>&1 | tail -30
elif [ "${1:-}" = "--install" ]; then
  echo "tool: installing cargo-llvm-cov (this compiles the tool; several minutes)..."
  if cargo install cargo-llvm-cov --locked 2>&1 | tail -3; then
    cargo llvm-cov --locked --summary-only 2>&1 | tail -30
  else
    echo "RESULT: cargo-llvm-cov install FAILED — see above."
  fi
elif command -v cargo-tarpaulin >/dev/null 2>&1; then
  echo "tool: cargo-tarpaulin (already installed)"
  cargo tarpaulin --locked --out Stdout 2>&1 | tail -20
else
  echo "tool: NONE available (no cargo-llvm-cov, no cargo-tarpaulin installed; llvm-tools component installed: $(rustup component list --installed 2>/dev/null | grep -c llvm-tools || true))"
  echo "RESULT: real line coverage could NOT be measured in this VM without installing a coverage tool."
  echo "Re-run with --install to attempt 'cargo install cargo-llvm-cov' (needs network + several minutes),"
  echo "or install tarpaulin. What WAS measured instead:"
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
