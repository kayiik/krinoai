# Playwright qualitative checklist — Krino desk, human-eye pass

Fill this in while looking at the screenshots under
`target/playwright-workflows/` (or a fresh run of
`tests/playwright_workflows.py`). The automated specs assert that views
render and buttons work; this checklist is for the things only a human
eye can judge. Mark each line PASS / ISSUE / N/A with a one-line note
and the screenshot name.

Run: `python3 tests/playwright_workflows.py --krino target/debug/krino --fake target/debug/examples/fake_agent`
Screenshots: `target/playwright-workflows/*.png` (1440x900, headless shell)

## 1. Home (`01-home.png`)

- [ ] The Assistant prompt is the obvious first thing; nothing competes with it.
- [ ] "Needs you" / "Working now" inspector cards read as status, not as empty boxes.
- [ ] Topbar counts (inbox / working / open missions) are legible and not clipped.
- [ ] Nothing looks like a placeholder that was never replaced (lorem ipsum, TODO, raw keys).

## 2. Rail navigation (`02-view-*.png`)

- [ ] Every rail label matches the view it opens (no label that opens something else).
- [ ] The active rail item is visibly distinct from the rest.
- [ ] No view renders a blank content area while its heading claims otherwise.
- [ ] Inbox / Missions / Workflows / Agents / Projects / Add-ons / Settings / Glossary all read as finished pages, not scaffolding.

## 3. Agents (`02-view-agents.png`)

- [ ] Each agent card says what the agent does in one line a non-technical operator understands.
- [ ] "Copilot · default model", "Guarded" / "Read-only", "Fresh per mission" badges are self-explanatory; nothing needs a glossary lookup to act on.
- [ ] The Assistant card ("Built in") does not look like just another agent — its special role is visible.

## 4. Add-ons (`11-addons.png`)

- [ ] Active vs Inactive is obvious at a glance (not only a small badge).
- [ ] Activate / Deactivate / Remove buttons say what they will do; no button label lies about its effect.
- [ ] After activating, the row's state change is visible without reloading.

## 5. New mission dialog (`04-new-mission-filled.png`, `05-mission-done.png`)

- [ ] The dialog explains what a mission is in plain language (title / brief / done-when).
- [ ] Required fields are marked; the Start button is disabled (or explains itself) until the form is valid.
- [ ] After starting, the new mission is findable in Missions without hunting.
- [ ] The completed mission's result is visible where a human would look for it.

## 6. Workflow start + run (`06-workflow-start-filled.png`, `07-workflow-run-done.png`)

- [ ] The Start dialog's Workspace field makes clear it wants a project folder, not a name.
- [ ] Inputs (JSON) does not scare a non-technical operator — or it says who it is for.
- [ ] The run page shows progress step by step; a stuck step is distinguishable from a waiting step.
- [ ] A completed run reads as completed (not "still running" or blank).

## 7. Gate card in the Inbox (`08-gate-card.png`)

- [ ] The card says WHAT is being asked, WHO asked, and WHAT happens on each button — Accept / Send back / Stop run are unambiguous.
- [ ] "Send back…" reveals where the work goes back to before anything is sent.
- [ ] After Accept, the card disappears and the run visibly moves on.

## 8. Human task (`09-human-task-inbox.png`, `10-human-task-detail.png`)

- [ ] **KNOWN ISSUE (J-human-task-ui):** no UI control completes a human task — the Inbox shows no human-task card and the task detail offers no Complete/Save button. Only the API (`POST /api/tasks/{id}/complete-human`) completes it. A run waiting on a person is therefore stuck from the desk's point of view.
- [ ] The waiting run at least SAYS it is waiting on a person (and on whom / for what).

## 9. Connections (`02-view-connections.png` / `02-view-connections-wedged.png`)

- [ ] **KNOWN ISSUE (J2):** opening #/connections wedges the tab — "Loading connections…" forever, no further clicks work, the tab must be closed. See the `connections_view_wedge` spec and `ui/modules/connections.js:24,83`.
- [ ] (When J2 is fixed) the page lists GitHub accounts with account, kind (App/OAuth), status and repos; Connect GitHub explains App-first vs OAuth before asking for secrets.

## 10. Layout / readability (all screenshots)

- [ ] No horizontal overflow at 1440px (the `rendering_eyeball` spec asserts this; confirm by eye too).
- [ ] No text is clipped, overlapped, or running under another element.
- [ ] No button label wraps awkwardly or is cut off.
- [ ] Long names (workflows, agents, missions) truncate gracefully instead of breaking the layout.
- [ ] Colour is never the ONLY signal for a state (e.g. Active vs Inactive also differs in text/icon).

## 11. Confusing states / misleading labels (write what you see)

- [ ] Any label, hint or empty-state message that a new operator would misread:
  - (write it here)
- [ ] Any state where the desk says one thing and means another (e.g. a count that never changes, a button that does nothing):
  - (write it here)

## Notes from the 2026-12-10 run (headless shell, mocked agents)

- Home, Agents, Inbox, Missions, Workflows render cleanly; topbar counts and rail are legible; agent cards read well. The Assistant card is the only one marked "Built in", which is the visible cue for its special role.
- Gate card (08-gate-card.png) is clear: what is asked, the upstream step with its result, a feedback note, and Accept / Send back… / Stop run. The prompt renders in a monospace box, which reads as "quoted text" — fine.
- Add-ons dialog (03-addon-active.png) explains itself well ("Activating installs into the library only — it creates no agent…"), the Active badge + Deactivate + Remove are obvious, and the toast confirms the action.
- Workflows empty state (02-view-workflows.png) says "No workflows yet" while two "Copy …" buttons for built-in blueprints sit above it — a new operator could read that as "there are no workflows at all". Minor wording nit, not a failure.
- Inbox while a run waits on a person (09-human-task-inbox.png) says "Your Inbox is clear" with "0 in Inbox" in the topbar, even though a mission is open and waiting on a human task. That is the visible face of the missing human-task control: the wait is invisible from the desk.
- J2 (Connections wedge) and the missing human-task completion control are the two human-visible defects found by this pass; everything else on the checklist passed by eye on the screenshots listed above.
- Full playbook result on this run: 7 passed, 2 failed (the 2 failures are exactly J2 and the human-task control). Deterministic workflow suite on the same build: W01–W22 pass, W00 fails (known J1 probe).
