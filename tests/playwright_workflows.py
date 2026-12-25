#!/usr/bin/env python3
"""Human-like Playwright playbook for Krino: the desk driven the way a
person drives it — open it, eyeball it, press its buttons, wait for
responses — against a disposable `krino serve` with the mocked fake
agent (examples/fake_agent.rs) standing in for every CLI/LLM. No real
LLM call is made anywhere in this file.

Specs:
  desk_loads               desk opens, connection Live, no JS errors
  rail_views_render        every rail destination renders, no blank view
                           (Connections is excluded: see
                           connections_view_wedge — it wedges the tab)
  connections_view_wedge   open #/connections in an isolated tab and prove
                           whether it wedges the renderer (issue J2)
  addons_activate_deactivate  Activate then Deactivate an add-on in Add-ons
  new_mission_ui           New mission dialog -> mission runs -> completes
  mission_evidence_ui      Create, edit and judge a measurable mission
  workflow_handoff_ui      Pass a settled output to a child run
  workflow_start_ui        Start a workflow run from the Workflows view
  gate_decide_ui           Accept a workflow gate from the Inbox card
  reviewed_runtime_ui      Accepted review keeps the lead's executed runtime
  human_task_ui            complete a human task from the Inbox
  rendering_eyeball        no horizontal overflow; screenshots for the
                           qualitative checklist

The fake agent needs a FAKE: script in the mission brief to report, so
the New-mission spec types one into the brief — that line is the mock
stand-in for a real agent doing the work, and the spec says so in its
notes. Everything else is pressed and read in the browser.

    python tests/playwright_workflows.py --krino target/debug/krino --fake target/debug/examples/fake_agent
        [--only desk_loads,gate_decide_ui] [--keep] [--evidence-dir target/playwright-workflows] [-v]

Prints PASS/FAIL/SKIP per spec with the reason, writes screenshots and
results.json under the evidence dir, and exits non-zero when any spec
fails (SKIP does not fail the run).
"""

import argparse
import json
import os
import pathlib
import sys
import time
import traceback

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import journeys
from journeys import Journey, fake_line, m4_step, m4_wait_run, ApiError, Failure

OPTIONS = None


class Skip(Exception):
    """The spec cannot run here; record it instead of failing."""


def find_chromium_shell():
    """The cached headless shell this VM already has (no download)."""
    cache = pathlib.Path(os.getenv("PLAYWRIGHT_BROWSERS_PATH", pathlib.Path.home() / ".cache" / "ms-playwright"))
    shells = sorted(cache.glob("chromium_headless_shell-*/chrome-headless-shell-linux64/chrome-headless-shell"))
    if shells:
        return str(shells[-1])
    return None


class Play:
    def __init__(self, journey, page, evidence):
        self.j = journey
        self.page = page
        self.evidence = evidence
        self.notes = []
        self.errors = []
        self.console_errors = []
        self.signed_in = False

    def note(self, message):
        self.notes.append(message)
        print(f"      note: {message}")

    def shot(self, name):
        path = self.evidence / f"{name}.png"
        self.page.screenshot(path=str(path), full_page=True)
        return str(path)

    def check(self, condition, message):
        if not condition:
            raise Failure(message)

    def open(self, fragment="#/"):
        # The desk reads #token=... once (bare hash) and keeps it in
        # sessionStorage; later navigations are plain fragment gotos.
        base = f"http://127.0.0.1:{self.j.server.port}/"
        if not self.signed_in:
            self.page.goto(base + f"#token={self.j.server.token}")
            self.signed_in = True
            if fragment != "#/":
                self.page.goto(base + fragment)
        else:
            self.page.goto(base + fragment)
        self.page.locator("#conn").wait_for(state="visible", timeout=15000)

    def wait_no_errors(self):
        self.check(not self.errors, f"page errors: {self.errors}")
        unexpected = [m for m in self.console_errors
                      if "Failed to load resource" not in m]
        self.check(not unexpected, f"console errors: {unexpected}")

    def wait_run(self, rid, pred, what, timeout=60):
        return m4_wait_run(self.j, rid, pred, what) if timeout <= 40 else \
            self.j.wait_until(
                lambda: (lambda r: r if pred(r) else None)(
                    self.j.get(f"/api/workflow-runs/{rid}")["run"]),
                timeout, what)


# ---------------------------------------------------------------------------
# specs
# ---------------------------------------------------------------------------

def desk_loads(p):
    """Desk opens, connection Live, no JS errors."""
    p.open("#/")
    from playwright.sync_api import expect
    expect(p.page.locator("#conn")).to_contain_text("Live", timeout=15000)
    p.page.wait_for_timeout(2000)  # let the first desk poll settle
    p.shot("01-home")
    p.wait_no_errors()
    body = p.page.locator("body").inner_text()
    p.check(len(body) > 200, "home view rendered almost nothing")
    p.check("Krino" in body or "Home" in body, "home view has no recognisable heading")


def rail_views_render(p):
    """Every rail destination renders instead of a blank view.

    Connections is deliberately NOT visited here: opening #/connections
    wedges the tab's renderer (issue J2 — see connections_view_wedge).
    Visiting it on the shared page would hang every spec after it.
    """
    from playwright.sync_api import expect
    for fragment, marker in [
            ("#/inbox", "Inbox"), ("#/missions", "Mission"),
            ("#/workflows", "Workflow"), ("#/agents", "Agent"),
            ("#/projects", "Project"),
            ("#/addons", "Add-on"), ("#/settings", "Settings"),
            ("#/glossary", "Glossary")]:
        p.open(fragment)
        p.page.wait_for_timeout(1200)
        body = p.page.locator("body").inner_text()
        p.check(len(body) > 200, f"{fragment} rendered almost nothing")
        p.check(marker.lower() in body.lower(),
                f"{fragment} shows no {marker!r} text")
        p.shot("02-view-" + fragment.strip("#/"))
    p.wait_no_errors()


def connections_view_wedge(p):
    """Open #/connections in an isolated tab: does it wedge the renderer?

    Root cause (verified by CDP stack sampling, 5/5 samples inside
    renderConnectionsPage): ui/app.js applyRoute calls renderConnectionsPage
    and then render() in the same synchronous stack. The first call starts
    the /api/connections fetch (connState.loading = true); the second call
    finds loading true, and loadConnections (ui/modules/connections.js:24)
    returns an already-resolved promise, so `.then(() =>
    renderConnectionsPage)` queues a microtask that re-enters
    renderConnectionsPage, which re-enters loadConnections, forever.
    Microtasks never yield: the fetch can never resolve, the 2s poll never
    fires, and the tab stops responding to clicks, navigation and CDP
    evaluate. A human opening Connections sees "Loading connections…"
    forever and the whole tab freezes.

    The check runs in a throwaway browser context so the wedge cannot
    take the shared page (and the rest of the playbook) down with it.
    It signs in on Home first and only then navigates to #/connections:
    that is the deterministic trigger — applyRoute calls
    renderConnectionsPage and then render() in the same synchronous
    stack, so the second call lands while the first fetch is still in
    flight. (Loading #/connections cold can slip past the race, which
    is why an earlier version of this spec passed by luck.)
    """
    browser = p.page.context.browser
    ctx = browser.new_context(viewport={"width": 1440, "height": 900})
    try:
        ctx.add_init_script(
            "sessionStorage.setItem('krino.token', %s)"
            % json.dumps(p.j.server.token))
        page = ctx.new_page()
        page.goto(f"http://127.0.0.1:{p.j.server.port}/#/",
                  wait_until="domcontentloaded")
        page.locator("#conn").wait_for(state="visible", timeout=15000)
        page.evaluate("location.hash = '#/connections'")
        for probe in (1, 2):
            page.wait_for_timeout(2000)
            try:
                text = page.locator("#conn").inner_text(timeout=3000)
            except Exception:
                try:
                    page.screenshot(path=str(p.evidence / "02-view-connections-wedged.png"),
                                    timeout=5000)
                except Exception:
                    pass  # a wedged renderer cannot screenshot either; expected
                raise Failure("J2: opening #/connections wedges the tab — "
                              "#conn stops responding within seconds "
                              "(microtask loop in renderConnectionsPage/ "
                              "loadConnections, ui/modules/connections.js:24,83; "
                              "applyRoute calls render() right after "
                              "renderConnectionsPage). The Connections view "
                              "is unusable; the tab must be closed and "
                              "reopened.")
            p.check("Live" in text, f"#conn reads {text!r} after opening Connections")
        p.note("Connections rendered without wedging — J2 did not reproduce")
        page.screenshot(path=str(p.evidence / "02-view-connections.png"))
    finally:
        ctx.close()


def addons_activate_deactivate(p):
    """Activate then Deactivate a marketplace item in Add-ons.

    The Marketplace rows (.av-row, Activate/Deactivate) live on the
    Marketplace tab of the "Add an add-on" dialog (#dlg-addon, opened
    by #btn-add-addon on the Add-ons page), not on the default tab
    (which shows installed add-ons as cards).
    """
    from playwright.sync_api import expect
    p.open("#/addons")
    add_btn = p.page.locator("#btn-add-addon")
    expect(add_btn).to_be_visible(timeout=15000)
    add_btn.click()
    tab = p.page.locator("#adt-marketplace")
    expect(tab).to_be_visible(timeout=15000)
    tab.click()
    rows = p.page.locator("#marketplace-list .av-row")
    expect(rows.first).to_be_visible(timeout=15000)
    p.page.wait_for_timeout(1500)
    activate = p.page.locator("#marketplace-list").get_by_role("button", name="Activate", exact=True)
    if activate.count() == 0:
        raise Skip("no Activate button in the Marketplace: every "
                   "marketplace item is already active or none is listed")
    # The list re-renders (keyed reconcile) on activation, so the row
    # node is replaced: re-locate it by its stable data-key after every
    # click instead of holding the pre-click element. (has_text with the
    # multi-line name does not match: Playwright collapses the row's
    # whitespace to single spaces.)
    first = p.page.locator("#marketplace-list .av-row").first
    key = first.get_attribute("data-key")
    name = first.locator(".av-name").inner_text().strip()
    activate.first.click()
    row = p.page.locator(f"#marketplace-list .av-row[data-key='{key}']")
    expect(row.get_by_role("button", name="Deactivate", exact=True)).to_be_visible(timeout=15000)
    expect(row.locator(".badge-done")).to_contain_text("Active", timeout=10000)
    p.note(f"activated {name!r} in the UI; it shows Active")
    p.shot("03-addon-active")
    row.get_by_role("button", name="Deactivate", exact=True).click()
    row = p.page.locator(f"#marketplace-list .av-row[data-key='{key}']")
    # After a deactivate the item stays installed, so the button reads
    # "Re-activate" (not "Activate") and the Active badge is gone.
    expect(row.get_by_role("button", name="Re-activate", exact=True)).to_be_visible(timeout=15000)
    p.check(row.locator(".badge-done").count() == 0,
            "the Active badge is still on the row after Deactivate")
    p.note(f"deactivated {name!r} again; Re-activate is back, Active badge gone")
    # Leave the desk clean: the dialog is modal, and an open dialog
    # intercepts pointer events for every spec that runs after this one.
    p.page.keyboard.press("Escape")
    expect(p.page.locator("#dlg-addon")).to_be_hidden(timeout=10000)
    p.wait_no_errors()


def new_mission_ui(p):
    """New mission dialog -> the mission runs -> it completes."""
    from playwright.sync_api import expect
    p.open("#/")
    p.page.locator("#btn-new").click()
    form = p.page.locator("#new-form")
    expect(form).to_be_visible(timeout=10000)
    brief = ("Write a one-line status note for the playbook.\n" + fake_line(
        [[{"report": {"result": "Status note written"}}]]))
    form.locator("#nw-brief").fill(brief)
    form.locator("#nw-done").fill("Status note written")
    form.locator("#nw-ws").fill(p.j.workspace)
    agent = form.locator("#nw-agent")
    expect(agent).to_be_visible()
    agent.select_option(label="Writer")
    p.shot("04-new-mission-filled")
    form.locator("#nw-start").click()
    task = p.j.wait_until(
        lambda: next((t for t in p.j.desk().get("tasks", [])
                      if "status note" in (t.get("title") or "").lower()
                      or "Status note" in (t.get("brief") or "")), None),
        30, "the new mission to appear on the desk")
    _, _, _ = p.j.wait_mission(task["id"])
    done = p.j.get(f"/api/missions/{task['id']}")["task"]
    p.check(done.get("status") == "done" and done.get("result") == "Status note written",
            f"mission ended {done.get('status')}: {done.get('result')!r}")
    p.note("the brief carries a FAKE: script line — the mock stand-in for "
           "a real agent doing the work; the pressing and waiting is real")
    p.open("#/missions")
    p.page.wait_for_timeout(1500)
    p.check("Status note" in p.page.locator("body").inner_text(),
            "the completed mission does not show in Missions")
    p.shot("05-mission-done")
    p.wait_no_errors()


def mission_evidence_ui(p):
    """Create and edit criteria, then review an independently attached file."""
    from playwright.sync_api import expect
    page, j = p.page, p.j
    p.open("#/missions")
    expect(page.locator("#conn")).to_contain_text("Live", timeout=15000)
    page.locator("#btn-new").click()
    form = page.locator("#new-form")
    title = "Check parser regression"
    form.locator("#nw-brief").fill(title + "\n" + fake_line(
        [[{"report": {"result": "Parser inspected"}}]]))
    form.locator("#nw-ws").fill(j.workspace)
    form.locator("#nw-agent").select_option(label="Writer")
    form.locator("#nw-add-criterion").click()
    form.locator("#nw-criteria textarea").fill("Parser tests pass")
    form.locator("#nw-board").click()
    task = j.wait_until(lambda: next((t for t in j.desk()["tasks"] if t["title"] == title), None),
                        20, "the mission to be created")
    p.check(task["criteria"] == [{"id": "C1", "text": "Parser tests pass"}], "missing UI criteria")
    page.locator("#work-board").get_by_role("button", name=f"Edit {task['code']}", exact=True).click()
    form.locator("#nw-criteria textarea").fill("All 17 parser tests pass")
    form.locator("#nw-save").click()
    expect(form).to_be_hidden()
    path = f"/api/missions/{task['id']}"
    p.check(j.get(path)["task"]["criteria"][0]["text"] == "All 17 parser tests pass", "UI edit lost")
    j.post(path + "/action", {"action": "start"})
    j.wait_mission(task["id"])
    p.open("#/inbox")
    page.get_by_role("button", name="Review criteria", exact=True).first.click(timeout=15000)
    dialog = page.locator("#dlg-task")
    expect(dialog).to_contain_text("All 17 parser tests pass")
    dialog.get_by_label("Verdict for C1").select_option("achieved")
    expect(dialog.get_by_role("button", name="Record verdict")).to_be_disabled()
    dialog.get_by_label("Evidence file").set_input_files({
        "name": "parser-output.txt", "mimeType": "text/plain", "buffer": b"17 tests passed"})
    dialog.get_by_role("button", name="Attach evidence").click()
    evidence = dialog.get_by_label("Evidence for C1")
    expect(evidence.locator("option")).to_have_count(2, timeout=10000)
    expect(dialog.get_by_label("Verdict for C1")).to_have_value("achieved")
    evidence.select_option(index=1)
    artifact = evidence.input_value()
    p.check(j.get(f"/api/artifacts/{artifact}") == "17 tests passed", "uploaded evidence differs")
    dialog.get_by_role("button", name="Accept mission", exact=True).click()
    expect(dialog).to_contain_text("Latest verdict · Achieved")
    expect(dialog).to_contain_text("Download parser-output.txt · v1")
    saved = j.get(path)["task"]
    p.check(saved["reviewed"] and saved["latest_verdict"]["evidence_artifact_versions"] ==
            [{"criterion_id": "C1", "artifact_id": artifact, "version": "1"}],
            "UI verdict did not retain the chosen evidence")
    with page.expect_download(timeout=5000) as download:
        dialog.get_by_role("button", name="Download parser-output.txt · v1").click()
    p.check(download.value.path().read_bytes() == b"17 tests passed", "download did not match the attachment")
    p.shot("mission-evidence")
    page.keyboard.press("Escape")
    p.wait_no_errors()


def workflow_handoff_ui(p):
    """Choose an output from a completed run and start the child in the desk."""
    from playwright.sync_api import expect
    j, page = p.j, p.page
    def workflow(name, key):
        step = {"key": key, "kind": "task", "role": "writer", "title": key,
                "brief": fake_line([[{"report": {"result": key + " complete"}}]]),
                "done_when": "Result saved", "depends_on": []}
        return j.post("/api/workflows", {"name": name, "definition": {"version": 2, "steps": [step]}})["workflow"]
    source = workflow("Desk ticket", "investigate")
    target = workflow("Desk fix", "fix")
    parent = j.post(f"/api/workflows/{source['id']}/runs",
                    {"workspace": j.workspace, "inputs": {}, "request_id": "desk-ticket"})["run"]["id"]
    completed = p.wait_run(parent, lambda r: r["status"] == "completed", "parent to finish")
    pin = m4_step(completed, "investigate")
    p.open("#/workflow-run/" + parent)
    page.get_by_text("Hand off to another workflow", exact=True).click(timeout=15000)
    page.get_by_label("Destination workflow").select_option(target["id"])
    page.get_by_role("button", name="Review handoff", exact=True).click()
    dialog = page.locator("#workflow-start")
    expect(dialog).to_contain_text(pin["artifact_id"])
    dialog.get_by_role("button", name="Start", exact=True).click()
    expect(dialog).to_be_hidden(timeout=10000)
    expect(page.get_by_role("link", name="Parent run")).to_have_attribute("href", "#/workflow-run/" + parent)
    child = page.url.split("#/workflow-run/")[-1]
    finished = p.wait_run(child, lambda r: r["status"] == "completed", "child to finish")
    p.check(finished["handoff"] == {"parent_run_id": parent, "step_key": "investigate",
            "artifact_id": pin["artifact_id"], "version": pin["artifact_version"]},
            "desk selected the wrong handoff source")
    expect(page.locator("#workflow-run-detail h1")).to_contain_text("completed", timeout=15000)
    p.shot("workflow-handoff")
    p.wait_no_errors()


def verified_delivery_editor(p):
    """Configuring a verifier must preserve the operator policy and artifact pin."""
    from playwright.sync_api import expect
    j = p.j
    template = next(b for b in j.desk()["workflow_blueprints"] if b["name"] == "PR-Driven Delivery")
    wf = j.post("/api/workflows", template)["workflow"]
    p.open("#/workflows")
    card = p.page.locator(f"[data-workflow-id='{wf['id']}']")
    card.get_by_role("button", name="Edit", exact=True).click()
    editor = p.page.locator("#workflow-editor")
    script = editor.locator("[data-step-kind='script']")
    script.get_by_label("Command", exact=True).fill(str(pathlib.Path(sys.executable).resolve()))
    script.get_by_label("Arguments (JSON array of strings)", exact=True).fill('["-I", "approved.py"]')
    editor.get_by_role("button", name="Save workflow", exact=True).click()
    expect(editor).not_to_be_visible(timeout=8000)
    saved = next(w for w in j.desk()["workflows"] if w["id"] == wf["id"])
    steps = {s["key"]: s for s in saved["definition"]["steps"]}
    gate = steps["delivery-gate"]
    p.check(gate.get("gate_policy", {}).get("rule", {}).get("kind") == "verified_delivery",
            "editing the verifier dropped the delivery rule")
    p.check(gate.get("artifact_input") == "steps.independent-review",
            "delivery no longer pins the review artifact")
    p.check(gate["gate_policy"]["route_back_to"] == ["implement", "local-test"],
            "delivery lost its rework targets")
    p.check(steps["local-test"]["args"] == ["-I", "approved.py"], "verifier edit missing")
    p.check(saved["definition"]["max_attempts"] == 3 and steps["implement"]["isolation"] == "worktree",
            "editor changed the rework limit or isolation")


def workflow_start_ui(p):
    """Start a workflow run from the Workflows view."""
    from playwright.sync_api import expect
    j = p.j
    steps = [
        {"key": "draft", "kind": "task", "role": "writer", "title": "draft",
         "brief": fake_line([[{"report": {"result": "Drafted"}}]]),
         "done_when": "Evidence reported", "depends_on": []},
        {"key": "review", "kind": "task", "role": "writer", "title": "review",
         "brief": fake_line([[{"report": {"result": "Reviewed"}}]]),
         "done_when": "Evidence reported", "depends_on": ["draft"]},
    ]
    wf = j.post("/api/workflows", {"name": "Playbook start-me",
                                   "definition": {"version": 2, "steps": steps}})["workflow"]
    mission = j.mission({"title": "Collect draft evidence", "brief": "Keep the reviewed draft",
                         "agent": "writer", "workspace": j.workspace, "auto": False,
                         "criteria": [{"id": "draft", "text": "The draft has a review"}]})
    p.open("#/workflows")
    row = p.page.locator(f"[data-workflow-id='{wf['id']}']")
    expect(row).to_be_visible(timeout=15000)
    start = row.get_by_role("button", name="Start run", exact=True)
    expect(start).to_be_visible(timeout=10000)
    start.click()
    dialog = p.page.locator("#workflow-start")
    expect(dialog).to_be_visible(timeout=10000)
    dialog.locator("input[name='workspace']").fill(j.workspace)
    dialog.locator("textarea[name='inputs']").fill("{}")
    dialog.get_by_label("Link evidence to mission").select_option(str(mission["id"]))
    p.shot("06-workflow-start-filled")
    dialog.get_by_role("button", name="Start", exact=True).click()
    p.page.wait_for_url("**#/workflow-run/*", timeout=20000)
    rid = p.page.url.split("#/workflow-run/")[-1].split("#")[0].split("?")[0]
    run = p.wait_run(rid, lambda r: r["status"] == "completed",
                     "the UI-started run to complete", timeout=60)
    p.check(all(m4_step(run, k)["status"] == "done" for k in ("draft", "review")),
            "UI-started run did not finish both steps")
    linked = j.get(f"/api/missions/{mission['id']}")["evidence"]
    p.check(run["mission_id"] == mission["id"] and {a["id"] for a in linked} ==
            {m4_step(run, k)["artifact_id"] for k in ("draft", "review")},
            "linked mission lacks workflow evidence")
    p.page.wait_for_timeout(1500)
    p.shot("07-workflow-run-done")
    p.wait_no_errors()


def gate_decide_ui(p):
    """Accept a workflow gate from its Inbox card."""
    from playwright.sync_api import expect
    j = p.j
    steps = [
        {"key": "draft", "kind": "task", "role": "writer", "title": "draft",
         "brief": fake_line([[{"report": {"result": "Drafted"}}]]),
         "done_when": "Evidence reported", "depends_on": []},
        {"key": "gate", "kind": "gate", "prompt": "Approve the draft",
         "depends_on": ["draft"], "send_back_targets": ["draft"]},
        {"key": "ship", "kind": "task", "role": "writer", "title": "ship",
         "brief": fake_line([[{"report": {"result": "Shipped"}}]]),
         "done_when": "Evidence reported", "depends_on": ["gate"]},
    ]
    wf = j.post("/api/workflows", {"name": "Playbook gate",
                                   "definition": {"version": 2, "steps": steps}})["workflow"]
    rid = j.post(f"/api/workflows/{wf['id']}/runs",
                 {"workspace": j.workspace, "inputs": {},
                  "request_id": "play-gate-1"})["run"]["id"]
    p.wait_run(rid, lambda r: m4_step(r, "gate")["status"] == "gate",
               "the gate to open")
    p.open("#/inbox")
    card = p.page.locator(".need-workflow-gate").first
    expect(card).to_be_visible(timeout=15000)
    p.check("Playbook gate" in card.inner_text(), "gate card is not for this workflow")
    p.shot("08-gate-card")
    card.get_by_role("button", name="Accept", exact=True).click()
    run = p.wait_run(rid, lambda r: r["status"] == "completed",
                     "the run to complete after Accept", timeout=60)
    p.check(m4_step(run, "ship")["status"] == "done",
            "ship step did not run after the UI Accept")
    p.page.wait_for_timeout(1500)
    p.check(p.page.locator(".need-workflow-gate").count() == 0,
            "the gate card is still in the Inbox after Accept")
    p.wait_no_errors()


def reviewed_runtime_ui(p):
    """An accepted mission retains Copilot after Writer's default changes to Agency."""
    from playwright.sync_api import expect
    j, page = p.j, p.page
    agent_path = "/api/agents/writer"
    p.check(j.get(agent_path)["agent"]["tool"] == "copilot", "Writer must start with Copilot")
    script = fake_line([[{"report": {"result": "Runtime fixture verified."}}]])
    rid = j.post("/api/reviewed-missions", {
        "brief": f"Verify the execution runtime\n{script}", "workspace": j.workspace,
        "agent": "writer", "reviewer": "analyst", "request_id": "play-reviewed-runtime",
    })["run"]["id"]
    p.wait_run(rid, lambda r: r["status"] == "gate", "independent review to reach the decision")
    p.open(f"#/workflow-run/{rid}")
    summary = page.locator(".reviewed-mission-summary")
    summary.get_by_role("button", name="Accept", exact=True).click()
    run = p.wait_run(rid, lambda r: r["status"] == "completed", "the mission to be accepted")
    expect(summary.get_by_text("Result accepted.", exact=True)).to_be_visible()
    launch = next(x for x in m4_step(run, "lead")["telemetry"]["native_launches"] if x["activation_recorded"])
    sid = launch["session_id"]
    lead = summary.locator(".handoff-who").filter(has=page.get_by_role("link", name="Writer", exact=True))
    expect(lead.locator("p")).to_have_text("Copilot · Krino host")
    try:
        p.check(j.post(agent_path, {"tool": "agency"})["agent"]["tool"] == "agency",
                "Writer's new default did not save")
        p.check(j.get(f"/api/sessions/{sid}")["session"]["tool"] == "copilot",
                "the executed session must still be Copilot")
        page.reload()
        expect(summary.get_by_text("Result accepted.", exact=True)).to_be_visible()
        expect(lead.get_by_role("link", name="Writer")).to_have_attribute("href", f"#/session/{sid}")
        expect(lead.locator("p")).to_have_text("Copilot · Krino host")
    finally:
        j.post(agent_path, {"tool": "copilot"})
    p.wait_no_errors()


def human_task_ui(p):
    """Save a human result in the Inbox and verify it completes the run."""
    from playwright.sync_api import expect
    j = p.j
    steps = [
        {"key": "draft", "kind": "task", "role": "writer", "title": "draft",
         "brief": fake_line([[{"report": {"result": "Drafted"}}]]),
         "done_when": "Evidence reported", "depends_on": []},
        {"key": "merge", "kind": "human_task", "title": "Merge the PR",
         "brief": "A person merges the approved PR.",
         "done_when": "PR merged", "depends_on": ["draft"]},
    ]
    wf = j.post("/api/workflows", {"name": "Playbook human task",
                                   "definition": {"version": 2, "steps": steps}})["workflow"]
    rid = j.post(f"/api/workflows/{wf['id']}/runs",
                 {"workspace": j.workspace, "inputs": {},
                  "request_id": "play-human-1"})["run"]["id"]
    run = p.wait_run(rid, lambda r: r["status"] == "awaiting_human",
                     "the run to await the person")
    task_id = m4_step(run, "merge")["task_id"]
    p.open("#/inbox")
    card = p.page.locator("article.need-human-task").filter(has_text="Merge the PR")
    expect(card).to_be_visible(timeout=15000)
    result = "Merged PR #42"
    card.get_by_role("textbox").fill(result)
    p.shot("09-human-task-inbox")
    with p.page.expect_response(f"**/api/tasks/{task_id}/complete-human") as response:
        card.get_by_role("button", name="Save & complete", exact=True).click()
    p.check(response.value.status == 200, f"Save failed: {response.value.status}")
    run = p.wait_run(rid, lambda r: r["status"] == "completed",
                     "the human-task run to complete after saving")
    merge = m4_step(run, "merge")
    p.check(merge["status"] == "done" and merge["output_summary"] == result,
            f"human step did not retain the submitted result: {merge}")
    p.shot("10-human-task-completed")
    p.wait_no_errors()


def rendering_eyeball(p):
    """No horizontal overflow; screenshots for the qualitative checklist."""
    for fragment, name in [("#/", "11-home"), ("#/workflows", "11-workflows"),
                           ("#/addons", "11-addons"), ("#/inbox", "11-inbox"),
                           ("#/agents", "11-agents")]:
        p.open(fragment)
        p.page.wait_for_timeout(1200)
        overflow = p.page.evaluate(
            "document.documentElement.scrollWidth - document.documentElement.clientWidth")
        p.check(overflow <= 1,
                f"{fragment} overflows horizontally by {overflow}px")
        p.shot(name)
    p.wait_no_errors()


SPECS = [
    ("desk_loads", desk_loads),
    ("rail_views_render", rail_views_render),
    ("connections_view_wedge", connections_view_wedge),
    ("addons_activate_deactivate", addons_activate_deactivate),
    ("new_mission_ui", new_mission_ui),
    ("mission_evidence_ui", mission_evidence_ui),
    ("workflow_handoff_ui", workflow_handoff_ui),
    ("workflow_start_ui", workflow_start_ui),
    ("verified_delivery_editor", verified_delivery_editor),
    ("gate_decide_ui", gate_decide_ui),
    ("reviewed_runtime_ui", reviewed_runtime_ui),
    ("human_task_ui", human_task_ui),
    ("rendering_eyeball", rendering_eyeball),
]


def run_one(name, function, play, index, total):
    started = time.time()
    status, reason = "PASS", ""
    play.errors = []
    play.console_errors = []
    try:
        function(play)
    except Skip as skip:
        status, reason = "SKIP", str(skip)
    except Failure as failure:
        status, reason = "FAIL", str(failure)
    except ApiError as error:
        status, reason = "FAIL", f"operator API error: {error}"
    except Exception as error:  # noqa: BLE001 - a harness bug must still report
        status, reason = "FAIL", f"{type(error).__name__}: {error}\n" + traceback.format_exc()
    elapsed = time.time() - started
    print(f"[{index}/{total}] {name:<28} {status}  ({elapsed:.1f}s)")
    if reason:
        print("      " + reason.replace("\n", "\n      "))
    for note in play.notes:
        print(f"      note: {note}")
    play.notes = []
    sys.stdout.flush()
    return {"spec": name, "status": status, "reason": reason,
            "seconds": round(elapsed, 2)}


def main():
    global OPTIONS
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--krino", help="path to krino binary")
    parser.add_argument("--fake", help="path to the fake_agent example executable")
    parser.add_argument("--only", help="comma-separated spec names")
    parser.add_argument("--keep", action="store_true",
                        help="keep the isolated server state and evidence")
    parser.add_argument("--evidence-dir", default=os.path.join("target", "playwright-workflows"),
                        help="project-local root for evidence and server state")
    parser.add_argument("--list", action="store_true", help="list the specs and exit")
    parser.add_argument("--timeout-scale", type=float, default=1.0,
                        help="multiply every timeout (slow machines)")
    parser.add_argument("-v", "--verbose", action="store_true")
    OPTIONS = parser.parse_args()
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(errors="replace")
    names = [name for name, _ in SPECS]
    if OPTIONS.list:
        for name, function in SPECS:
            print(f"{name:<28} {function.__doc__.splitlines()[0]}")
        return 0
    if not OPTIONS.krino or not OPTIONS.fake:
        parser.error("--krino and --fake are required")
    for label in ("krino", "fake"):
        path = os.path.abspath(getattr(OPTIONS, label))
        if not os.path.isfile(path):
            parser.error(f"--{label}: no file at {path}")
        setattr(OPTIONS, label, path)
    journeys.OPTIONS = OPTIONS
    tmpdir = os.path.join(os.path.abspath(OPTIONS.evidence_dir), "tmp")
    os.makedirs(tmpdir, exist_ok=True)
    os.environ["TMPDIR"] = tmpdir
    evidence = pathlib.Path(OPTIONS.evidence_dir)
    evidence.mkdir(parents=True, exist_ok=True)
    selected = SPECS
    if OPTIONS.only:
        wanted = [n.strip() for n in OPTIONS.only.split(",") if n.strip()]
        unknown = [n for n in wanted if n not in names]
        if unknown:
            parser.error(f"unknown spec(s) {unknown}; choose from {names}")
        selected = [(n, f) for n, f in SPECS if n in wanted]
    print(f"Krino Playwright playbook (mocked agents, no real LLM calls)\n"
          f"  krino: {OPTIONS.krino}\n  fake:  {OPTIONS.fake}")

    from playwright.sync_api import sync_playwright
    shell = find_chromium_shell()
    print(f"  chromium: {shell or 'playwright default'}")
    journey = Journey("playwright-desk")
    results = []
    try:
        journey.start_server()
        with sync_playwright() as pw:
            launch = {"headless": True, "args": ["--no-sandbox"]}
            if shell:
                launch["executable_path"] = shell
            browser = pw.chromium.launch(**launch)
            context = browser.new_context(viewport={"width": 1440, "height": 900})
            page = context.new_page()
            play = Play(journey, page, evidence)
            page.on("pageerror", lambda e: play.errors.append(str(e)))
            page.on("console", lambda m: play.console_errors.append(m.text)
                    if m.type == "error" else None)
            for i, (name, function) in enumerate(selected, 1):
                results.append(run_one(name, function, play, i, len(selected)))
            context.close()
            browser.close()
    finally:
        journey.stop_all()
    summary = {}
    for r in results:
        summary.setdefault(r["status"], []).append(r["spec"])
    (evidence / "results.json").write_text(
        json.dumps({"results": results, "summary": summary}, indent=2),
        encoding="utf-8")
    print(f"\n{len(summary.get('PASS', []))} passed, "
          f"{len(summary.get('FAIL', []))} failed, "
          f"{len(summary.get('SKIP', []))} skipped"
          + (f" — failed: {', '.join(summary.get('FAIL', []))}" if summary.get("FAIL") else ""))
    print(f"evidence: {evidence}")
    if not OPTIONS.keep:
        journey.cleanup()
    else:
        print(f"kept {journey.root}")
    return 1 if summary.get("FAIL") else 0


if __name__ == "__main__":
    sys.exit(main())
