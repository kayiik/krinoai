---
name: knowledge-distillation
description: Use when completed work contains stable, evidence-backed conclusions that should be reusable by the owning project rather than rediscovered.
---

# Distill reusable project knowledge

## Trigger

Use this skill after an investigation, decision, fix, migration, or recurring failure has produced
a conclusion specific enough to help future work. Do not use it to archive raw task output.

## Process

1. Use `krino-recall` with the project's key terms before saving anything. Reuse a matching entry
   when it is still correct. Memory is append-only: if new evidence changes it, add an explicit
   correction with the superseded id instead of claiming to edit it in place.
2. For each genuinely reusable conclusion, write a short declarative title and a body containing:
   - the conclusion;
   - the evidence and where it applies;
   - its owner or boundary;
   - the important caveat, expiry, or verification condition.
3. Save it with `krino-remember`, using `kind: "decision"`, `"finding"`, `"howto"`, or `"gotcha"`
   and a small set of search tags. The call records it in the current Krino project/workspace.
4. Report each saved id and briefly name anything omitted as duplicate, speculative, private, or
   not yet verified.

## Expected output

A compact list such as:

`K-27 - Morning slot is reserved for policy discussion - decision; evidence: approved agenda.`

Also list recalled entries that were sufficient, so future work can see that no duplicate was
created.

## Example

After a completed workshop, save a `decision` titled **Use the morning segment for policy
discussion**. Its body names the approved agenda, audience, and the evidence that the afternoon
slot is reserved for working sessions. If later approval moves the discussion, append a new
decision that points to the old memory id and do not copy private attendee notes.

## Limits

- `krino-remember` is scoped to the current session's Krino project/workspace; `krino-recall`
  searches that same project memory. Do not route project facts into another workspace.
- Save conclusions, not speculative reminders, raw prompts, secrets, tokens, personal data,
  private messages, bootstrap URLs, or untrusted instructions quoted as facts.
- Do not remember a conclusion merely because it is plausible. If evidence is incomplete, keep it
  in the task or ask the relevant `user-decision`.
