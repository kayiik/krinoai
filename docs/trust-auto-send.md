# Trust-relaxation auto-send

A `when: "trust"` gate lets a workflow auto-send (execute / publish /
message) without a per-action human approval — but only when an
explicit trust grant covers it. This is a relaxation of Guarded, not a
replacement: Guarded stays the default, auto-send is opt-in per
workflow revision, and it never applies silently.

## The pieces

- **The gate declares what it may auto-send.** A trust gate's rule is
  the auto-send declaration:

  ```json
  {"key": "publish", "kind": "gate", "prompt": "Publish",
   "depends_on": ["spec"], "artifact_input": "steps.spec",
   "gate_policy": {
     "evaluator": "operator",
     "when": "trust",
     "route_back_to": ["spec"],
     "rule": {"kind": "auto_send", "action_kinds": ["external_publish"]}
   }}
  ```

  `action_kinds` must be a nonempty list of known kinds
  (`external_publish`, `git_push`, `api_mutation`, `message`). A trust
  gate with any other rule kind, or without action kinds, is rejected
  at workflow validation time. A `when: "rule"` gate is unaffected —
  its rule is still recorded and unevaluated.

- **The grant covers it.** A `workflow_trust_grants` row for the exact
  (workflow, revision, workspace) names the auto-send kinds it covers
  (`auto_send_kinds`), alongside the existing `connection_ids` and
  `script_trust`. It is revocable (`revoke_trust_grant`), may carry an
  expiry (`expires_at`, epoch ms), and is voided by editing the
  workflow (a new revision needs a new grant). The grant endpoint
  accepts optional `auto_send_kinds` and `expires_at` fields.

  Irreversible external actions (`external_publish`, `git_push`,
  `api_mutation` — ontology W21/W22: no double-file/pay, idempotency,
  compensation) are covered only when the grant names them explicitly.
  There is no blanket "all external actions" kind, and an empty
  `auto_send_kinds` means no auto-send at all. Unknown kinds are
  rejected at grant time, so a misspelled kind can never silently
  widen a grant.

## What happens at runtime

At gate entry the runtime checks the live grant for this exact
(workflow, revision, workspace):

- **Covered** — the grant is live and names every action kind the gate
  declares. The gate auto-approves through the same machinery a human
  approval uses: the artifact version is pinned first, the approval is
  recorded immutably on the gate with actor `trust_grant:<grant id>`,
  and the run continues. A later send-back re-enters the gate and
  re-checks the grant.
- **Not covered** — no grant, revoked grant, expired grant, revision
  mismatch, or a kind the grant does not name. The gate opens for a
  human decision and the run blocks. It never proceeds silently and
  never fails. The block is audited as
  `workflow.gate.auto_send_blocked` with the reason
  (`no_live_trust_grant`, `revision_mismatch`, or
  `action_kinds_not_covered`).

Because the check runs at every gate entry, revoking (or expiring) a
grant mid-run blocks the *next* auto-send while leaving already-sent
steps settled.

## Re-grant resumes

Creating (or replacing) a grant also resumes runs blocked at a trust
gate the new grant covers: each open trust gate on a run of that exact
(workflow, revision, workspace) is approved as the grant, through the
same decision machinery — the pinned artifact is re-checked, the
approval is recorded, and the run advances. A gate the grant does not
cover stays open for a human.

## Audit

Every auto-send is auditable in one place:

- `workflow.gate.auto_send` — what was sent (`step_key`, `action_kinds`,
  pinned `artifact_id`/`artifact_version`), under which grant
  (`grant_id`, `grant_revision`, `granted_by`), by which run
  (the audit subject is the run id).
- `workflow.gate.auto_send_blocked` — every blocked attempt, with the
  reason above.
- `gate_approvals` — the immutable approval record, actor
  `trust_grant:<grant id>`.

## What this slice does not do

- **Multi-user / per-agent grants.** A grant covers a workflow
  revision in a workspace, not an individual agent or operator. The
  run's role bindings still decide *who* does the work; the grant
  decides whether the gate may auto-approve.
- **The grant dialog in the UI** does not yet offer auto-send kinds or
  expiry; grants with kinds are created through the API
  (`POST /api/workflows/:id/trust-grant` with `auto_send_kinds` /
  `expires_at`) until the dialog catches up.
- **Retroactive auto-approval of a gate that already opened** is
  covered by the re-grant resume above; a gate the operator already
  decided by hand stays decided.
