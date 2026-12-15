#!/bin/bash
# Krino final gate — FAST DETERMINISTIC INNER LOOP.
# Runs only the targeted unit/integration tests named in gate/TESTS.md §1
# (mocked CLI, in-process, no servers, no network, no LLM). This is the loop
# you iterate: fix -> run this -> green -> only then run the heavy checkpoint
# (gate/run_gate.sh --heavy). Full deterministic suite (whole cargo test +
# m4 and m5 journeys) is gate/run_gate.sh --full-deterministic, run before a heavy
# checkpoint, not inside this loop.
# Usage: gate/run_deterministic.sh [--json gate/deterministic_results.json]
set -u
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"
OUT="${2:-gate/deterministic_results.json}"
mkdir -p gate/.state
LOG="gate/.state/deterministic.log"
: > "$LOG"
pass=0; fail=0
run_filter() {
  local id="$1"; shift
  local filter ok=1
  # Cargo succeeds even when no runnable test matched. Check each requested
  # filter separately so a surviving sibling cannot hide a renamed test.
  for filter in "$@"; do
    echo "=== $id : cargo test --locked -- $filter ===" | tee -a "$LOG"
    if ! cargo test --locked --quiet -- "$filter" >"$LOG.filter" 2>&1; then
      ok=0
    elif ! grep -Eq '^test result: ok\. [1-9][0-9]* passed' "$LOG.filter"; then
      echo "No test ran for $filter" | tee -a "$LOG"
      ok=0
    fi
    cat "$LOG.filter" >>"$LOG"
  done
  if [ "$ok" -eq 1 ]; then
    echo "PASS $id" | tee -a "$LOG"; pass=$((pass+1)); echo "\"$id\": \"pass\"," >> "$OUT.tmp"
  else
    echo "FAIL $id (see $LOG)" | tee -a "$LOG"; fail=$((fail+1)); echo "\"$id\": \"fail\"," >> "$OUT.tmp"
  fi
}
: > "$OUT.tmp"
run_filter U-N6  runner::process::tests::suspended_child_stays_stopped_until_resume_and_can_be_discarded
run_filter U-B4  relay::leases
run_filter U-RelayWorker runner::tests::relay_worker
run_filter U-A1  relay::protocol relay::client
run_filter U-A2  secrets_are_encrypted_at_rest_and_legacy_rows_migrate_on_read
run_filter U-C1  rule_and_trust_gates_require_a_rule_with_a_kind v2_task_role_gate_policy_and_constraints gate_routes_must_target_immediate_successors conditional_gate rule_gate_relaxes_after_n_consecutive_approvals
run_filter U-C2  reviewer_gate_dispatches_a_review_task_and_applies_its_recommendation
run_filter U-C3  settings_trust_describes_policy_without_exposing_grants trust_gate_auto_send_covered_by_grant trust_gate_revoked_grant_blocks
run_filter U-E1  clock::local
run_filter U-D2  failure_policy_retry_limit_and_compensation_validation
run_filter U-I1-store m4_workflow_def
run_filter U-I3 web::m4::tests::m5_script_lifecycle
echo "{\"pass\": $pass, \"fail\": $fail, \"results\": {" > "$OUT"
sed '$ s/,$//' "$OUT.tmp" >> "$OUT"
echo "}}" >> "$OUT"
rm -f "$OUT.tmp" "$LOG.filter"
echo "DETERMINISTIC INNER LOOP: pass=$pass fail=$fail (log: $LOG, json: $OUT)"
[ "$fail" -eq 0 ]
