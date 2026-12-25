---
name: tech-design
description: Use when a consequential engineering change needs evidence-backed alternatives, an inspectable component or data-flow diagram, and an implementation boundary.
---

# Produce an inspectable technical design

## Trigger

Use this skill before implementing a cross-component change, a public contract, state ownership,
security-sensitive flow, migration, or verification design whose tradeoffs need to be reviewed.

## Design pass

1. Begin with `krino-state`, inspect the relevant local code and contracts, and separate verified
   facts from hypotheses.
2. State the problem, user-visible outcome, constraints, authority boundaries, and explicit
   non-goals.
3. Name at least two viable designs. For each, explain the component and data flow, failure and
   recovery behavior, compatibility impact, operational cost, and how it would be tested.
4. Recommend one option with a reason. Include a concise Mermaid diagram showing components,
   ownership, and the important data or control edges; prose alone is not sufficient.
5. Resolve ambiguity with `clarify-scope`. Put consequential owner choices in one
   `krino-publish_questions` round and do not invent approval from likely defaults.
6. Finish with an implementation boundary: files or contracts expected to change, verification
   evidence, rollout and rollback conditions, and unresolved risks.

After stable decisions, `knowledge-distillation` may save narrow conclusions for the owning
project. Do not store the whole design, private discussion, or untrusted source text.

## Expected output

The design includes:

- evidence and assumptions;
- alternatives and a reasoned recommendation;
- an inspectable component/data-flow diagram;
- contracts, failure behavior, verification, and rollout;
- the exact decision or Question Round ids still needed before implementation.

## Example

For isolated worktree verification, compare direct testing in the implementation worktree with an
operator-selected verification checkout:

```mermaid
flowchart LR
    I[Implementation commit] --> V[Approved verification checkout]
    O[Operator] -->|check exact HEAD and trust verifier| V
    V --> T[Fixed local verifier]
    T -->|checked commit plus test result| R[Fresh read-only reviewer]
```

The direct option is cheaper to arrange but gives weaker separation and can make a logical-project
test look like worktree evidence. The configured-checkout option adds setup and a human
identity-check cost, but is easier to inspect and keeps the execution boundary explicit. Accept it
when the exact commit matches, the fixed verifier is separately trusted, the receipt records its
checked commit, and an independent review has the result; otherwise remain blocked.

## Limits

This skill designs; it does not implement, publish, import remote code, grant directory access, or
treat a Git URL or hash as executable authority. Keep the design grounded in exact local evidence
and name any real-host or platform evidence that is still missing.
