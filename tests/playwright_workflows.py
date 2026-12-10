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
  workflow_start_ui        Start a workflow run from the Workflows view
  gate_decide_ui           Accept a workflow gate from the Inbox card
  human_task_ui            find (or fail to find) a UI control to complete
                           a human task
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
    cache = pathlib.Path.home() / ".cache" / "ms-playwright"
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
    p.open("#/workflows")
    p.page.wait_for_timeout(1500)
    row = p.page.locator("text=Playbook start-me").first
    expect(row).to_be_visible(timeout=15000)
    row.click()
    p.page.wait_for_timeout(1200)
    start = p.page.get_by_role("button", name="Start run", exact=True)
    expect(start).to_be_visible(timeout=10000)
    start.click()
    dialog = p.page.locator("#workflow-start")
    expect(dialog).to_be_visible(timeout=10000)
    dialog.locator("input[name='workspace']").fill(j.workspace)
    dialog.locator("textarea[name='inputs']").fill("{}")
    p.shot("06-workflow-start-filled")
    dialog.get_by_role("button", name="Start", exact=True).click()
    p.page.wait_for_url("**#/workflow-run/*", timeout=20000)
    rid = p.page.url.split("#/workflow-run/")[-1].split("#")[0].split("?")[0]
    run = p.wait_run(rid, lambda r: r["status"] == "completed",
                     "the UI-started run to complete", timeout=60)
    p.check(all(m4_step(run, k)["status"] == "done" for k in ("draft", "review")),
            "UI-started run did not finish both steps")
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


def human_task_ui(p):
    """Complete a human task — from the UI if it offers a control."""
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
    p.wait_run(rid, lambda r: r["status"] == "awaiting_human",
               "the run to await the person")
    task_id = m4_step(p.j.get(f"/api/workflow-runs/{rid}")["run"], "merge")["task_id"]
    p.open("#/inbox")
    p.page.wait_for_timeout(1500)
    p.shot("09-human-task-inbox")
    body = p.page.locator("body").inner_text()
    # Look for any control that could complete the human task: an inbox
    # card for it, or a button on the task detail.
    p.open("#/missions")
    p.page.wait_for_timeout(1500)
    mission = p.page.locator(f"text=T-{task_id}").first
    control_found = False
    if mission.count():
        mission.click()
        p.page.wait_for_timeout(1500)
        p.shot("10-human-task-detail")
        detail = p.page.locator("body")
        for label in ("Complete", "Mark complete", "Save", "Done"):
            if detail.get_by_role("button", name=label, exact=True).count():
                control_found = True
                p.note(f"task detail offers a {label!r} button")
                break
    if not control_found:
        # No UI path: complete through the API so the run still finishes,
        # and fail the spec on the missing control.
        p.j.post(f"/api/tasks/{task_id}/complete-human",
                 {"result": "Merged PR #42"})
        p.wait_run(rid, lambda r: r["status"] == "completed",
                   "the human-task run to complete after the API completion")
        raise Failure("no UI control completes a human task: the Inbox "
                      "shows no human-task card and the task detail offers "
                      "no Complete/Save button (only the API completes it)")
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
    ("workflow_start_ui", workflow_start_ui),
    ("gate_decide_ui", gate_decide_ui),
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
